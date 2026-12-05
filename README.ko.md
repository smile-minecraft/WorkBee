# WorkBee

[English](README.md) | [繁體中文](README.zh-TW.md) | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | 한국어

[![Latest Release](https://img.shields.io/github/v/release/smile-minecraft/WorkBee)](https://github.com/smile-minecraft/WorkBee/releases/latest)
[![CI](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg)](https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#라이선스)

WorkBee는 고동시성 서브에이전트 스웜을 위해 설계된 경량 단일 바이너리 Rust ACP 에이전트 겸 Orchestrator MCP 서버입니다. 빠른 모델을 기본 실패-닫힘(fail-closed) OS 샌드박스 안에서 실행하며, 결정적 컨텍스트 거버넌스, 호스트 리소스 제한, 시스템 디스크 누적 방지를 제공합니다.

## 주요 기능

- **단일 바이너리, 이중 프로토콜 인터페이스**: 하나의 `workbee` 실행 파일이 stdio 기반 ACP v1 에이전트(`workbee`), Orchestrator MCP 서버(`workbee mcp`), 그리고 필요 시 자기 재실행으로 구동되는 공유 로컬 Unix Domain Socket 브로커(`workbee --broker`) 역할을 모두 수행합니다.
- **실패-닫힘 OS 샌드박스**: macOS Seatbelt(`.sb`) 및 Linux Landlock/`rlimit` 격리를 적용하고 `process_group(0)` 프로세스 트리 정리, 정규화 경로 및 `scopePaths` 경계 검사, 세 가지 내장 프로필(`scout`, `editor`, `verifier`)을 제공합니다.
- **내장 Code Mode 샌드박스**: 모델에는 `search_tools`와 `execute_code` 두 가지 고정 도구만 노출하며, `rquickjs`(QuickJS-NG) 기반으로 사전 검증(pre-flight), 16 MiB / 10초 / 12회 호스트 호출 상한, 6 KB 출력 스필을 강제합니다.
- **KV-캐시 거버넌스**: 스웜 워커 전반에서 프롬프트 프리픽스를 바이트 단위로 동일하게 유지하고(`.workbee/RULES.md` 1,500토큰 상한), `blake3` Prefix Hash Guard로 드리프트를 감지하며, Loop Breaker로 반복 오류를 차단하고 읽기 전용 호출을 브로커 RAM에 캐시합니다.
- **호스트 보호 및 제한된 스토리지**: I/O(`max_io_concurrency = 20`)와 무거운 로컬 실행(`max_exec_concurrency = 3`) 풀을 분리하고, RAM 압박 시(`min_free_ram_ratio = 0.20`) 실행 허가를 제한하며, macOS `/Volumes/` 마운트 지점 검증과 `workbee gc` 보존 정책을 적용합니다.

## 빠른 시작

### 설치

WorkBee `v0.1.1`은 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/tag/v0.1.1)에 게시되었으며, macOS(`aarch64-apple-darwin`, `x86_64-apple-darwin`) 및 Linux(`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) 사전 빌드 바이너리와 `workbee-installer.sh`, `workbee.rb`, `sha256.sum`을 제공합니다. Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap)도 활성화되어 있습니다.

> **검증 현황**: Homebrew 설치(`brew install smile-minecraft/tap/workbee`) 및 `brew test`는 macOS arm64 실제 환경에서 검증되었습니다. 셸 인스톨러, Intel macOS(`x86_64-apple-darwin`), Linux 릴리스 아티팩트는 `v0.1.1`에 포함되어 배포되었으나 대상 하드웨어에서의 실기 검증은 아직 완료되지 않았습니다.

| 설치 경로 | 명령어 | 적합한 경우 |
| :--- | :--- | :--- |
| Homebrew (macOS / Linuxbrew) | `brew install smile-minecraft/tap/workbee` | 일반 설치 및 `brew upgrade` (macOS arm64 검증 완료) |
| 셸 인스톨러 | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Homebrew가 없는 깨끗한 Linux 또는 macOS 호스트; `$CARGO_HOME/bin`(또는 `~/.cargo/bin`)에 설치 |
| 소스에서 빌드 | `cargo install --path crates/workbee-cli` | 체크아웃된 저장소에서 로컬 빌드 (Rust `>= 1.95` 필요) |

> 릴리스 아티팩트는 `dist-workspace.toml`을 기반으로 `cargo-dist`(`0.34.0`)가 생성한 `.github/workflows/release.yml`에서 빌드되며, CI는 `dist generate --mode=ci --check`로 워크플로 동기화를 검증합니다. 각 릴리스에는 `workbee.rb`가 첨부되며, `smile-minecraft/homebrew-tap`(`Formula/workbee.rb`)은 릴리스 후 수동으로 유지 관리됩니다.

### 첫 실행

```sh
workbee init --data-dir /Volumes/YourExternalDrive/WorkBeeData
workbee doctor
```

`workbee init`은 `~/.config/workbee/config.toml`(또는 `WORKBEE_CONFIG` 경로)을 생성하고 데이터 디렉터리(기본값 `~/.workbee`, 또는 `WORKBEE_DATA_DIR` / `--data-dir`)를 준비합니다. `--data-dir`는 외장 드라이브 경로로 지정하는 것을 권장하며, macOS에서는 `/Volumes/...` 경로가 실제 마운트 지점인지 쓰기 전에 먼저 검증해 마운트되지 않은 드라이브가 시스템 디스크에 기록되는 것을 방지합니다.

`workbee doctor`는 호스트의 샌드박스 백엔드, `git`, `rg`, `workbee` 실행 파일, `config.toml`, `data_dir`을 진단합니다. 차단 수준의 오류가 있으면 0이 아닌 종료 코드를 반환하므로 스크립트의 사전 점검 단계로 바로 사용할 수 있습니다.

### 운영 명령어

| 명령어 | 설명 |
| :--- | :--- |
| `workbee` | stdio를 통해 ACP v1을 제공합니다(하위 명령어가 없을 때의 기본 모드). |
| `workbee mcp` | stdio를 통해 경량 Orchestrator MCP 서버를 실행합니다. |
| `workbee --broker` | 로컬 Unix Domain Socket 리소스 브로커 데몬으로 실행합니다(일반적으로 클라이언트가 자동 시작하며, 사전 예열이나 프로세스 관리자 제어 시에만 직접 실행). |
| `workbee init [--data-dir <DATA_DIR>] [--force]` | 데이터 디렉터리를 검증하고 `config.toml`을 생성합니다. `--force`가 없으면 기존 설정 파일을 보존합니다. |
| `workbee doctor` | 샌드박스 백엔드, `git`, `rg`, 실행 파일, `config.toml`, 데이터 디렉터리를 실시간 진단합니다. |
| `workbee gc` | 실행 중인 브로커 없이도 오래된 worktree, 누수된 스필, 만료된 트랜스크립트를 회수하고 텔레메트리 로테이션 상태를 보고합니다. |
| `workbee help [COMMAND]` | CLI 도움말(`-h` / `--help`)을 출력하며, `-V` / `--version`은 바이너리 버전을 출력합니다. |

## WorkBee 연동하기

### T3 Code (ACP 에이전트)

T3 Code는 stdio 기반 ACP v1으로 통신합니다. 인자 없이 `workbee`를 가리키도록 커스텀 에이전트를 설정하세요:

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

에이전트는 `agentInfo { name: "workbee", version }`을 보고하고 모든 세션의 기본값을 실패-닫힘 `scout` 프로필로 설정하며, 단계별 `session/update` 진행 상황을 스트리밍하고 `session/cancel`을 즉시 처리합니다. 범용 ACP 클라이언트의 실행 기본값은 `config.toml`의 `[acp]` 섹션(`default_profile`, `max_profile`, `scope_to_cwd`, `keep_worktree`)에서 설정하며, `--default-profile`, `--max-profile`, `--scope-to-cwd`, `--keep-worktree`(또는 `WORKBEE_DEFAULT_PROFILE`, `WORKBEE_MAX_PROFILE`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`)로 등록별로 덮어써 역할별 엔트리를 등록하거나, `session/set_config_option`으로 `profile`과 `budget`(`quick`, `standard`, `deep`)을 전환하고, 독립된 줄에 둔 비승격 `<!-- workbee: {...} -->` 디렉티브로 추적 정보와 쓰기 범위 축소를 전달할 수 있습니다(오케스트레이터가 앞에 자체 지시문을 붙여도 동작합니다). 각 `editor` 턴이 끝나면 유지된 worktree, 브랜치, 커밋, 변경 파일을 일반 텍스트로도 보고합니다. `_meta.workbee`는 `profile`, `scopePaths`, `model`, `projectId`, `workId`, `tags`, `skills`, `useWorktree`, `keepWorktree`, `maxSteps`, `maxContextTokens`, `timeoutSecs`를 지원하며, 모든 상한은 `config.toml` 기준으로 클램핑되어 축소된 항목은 `_meta.telemetry.clampedFields`로 반환됩니다.

`workbee-scout` / `workbee-verifier` / `workbee-editor` 등록 예시, 단일 동적 등록, 디렉티브 축소 규칙, ACP와 `bee_spawn` MCP 선택 기준은 영문 [통합 가이드](docs/integration.md)를 참고하세요.

### Claude Code / OpenCode / Codex / Pi (Orchestrator MCP)

오케스트레이터 에이전트는 4개의 MCP 도구(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`)를 통해 스웜을 디스패치합니다. `workbee mcp`를 설정하세요:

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

MCP 인터페이스는 이 4개 도구로만 의도적으로 고정되어 있어 `config.toml` 수정, 샌드박스 완화, 네트워크 개방 도구는 노출되지 않습니다.

### 단일 브로커 공유

런타임 디렉터리(기본값 `/tmp/workbee-<uid>` 또는 `WORKBEE_RUNTIME_DIR`)당 ACP나 MCP 구분 없이 모든 클라이언트 프로세스가 하나의 데몬을 공유합니다. 시작 시 `broker.lock`으로 중재되므로 20개의 클라이언트가 동시에 실행되어도 브로커는 정확히 **하나**만 시작되며, 두 프로토콜이 충돌 없이 동시에 브로커를 구동할 수 있습니다.

`workbee --broker`는 데몬을 미리 예열하거나 프로세스 관리자 아래서 감독할 때만 명시적으로 실행하면 됩니다.

### 독립 실행 및 외부 트래커 연동

WorkBee는 외부 의존성 없이 단독으로 동작하며 외부 트래커 데이터베이스를 읽거나 쓰지 않습니다. SmileWork 같은 외부 작업 트래커는 단방향으로 연동됩니다. 호출 측이 `bee_spawn`, `_meta.workbee`, 또는 `<!-- workbee: {...} -->`로 `workId`, `projectId`, `tags`를 전달하면 WorkBee가 이를 `completedCommit`과 함께 `<data_dir>/telemetry.jsonl`(`schemaVersion: 1`), `bee_status`, `_meta.telemetry`에 그대로 기록하고, 트래커가 `telemetry.jsonl`을 읽기 전용으로 수집합니다. 자세한 내용은 [통합 가이드](docs/integration.md)를 참고하세요.

## 설정

- `WORKBEE_CONFIG`는 기본 설정 파일 경로(`~/.config/workbee/config.toml`)를 재정의합니다.
- `WORKBEE_DATA_DIR`은 `config.toml`의 `storage.data_dir`을 재정의합니다(둘 다 미설정 시 `~/.workbee` 사용).
- `WORKBEE_RUNTIME_DIR`은 `broker.sock`과 `broker.lock`이 위치하는 `/tmp/workbee-<uid>`를 재정의합니다.
- `WORKBEE_DEFAULT_PROFILE`, `WORKBEE_MAX_PROFILE`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`는 `config.toml`의 `[acp]` ACP 실행 기본값을 덮어씁니다(`--default-profile`, `--max-profile`, `--scope-to-cwd`, `--keep-worktree`와 동일).
- `config.toml`의 `[budgets.quick]`, `[budgets.standard]`, `[budgets.deep]`은 기본 예산 비율(`1/4`, `1/2`, `1x`)을 재정의하며 항상 `[limits]` 상한 내로 클램핑됩니다.
- `config.toml`에 `[mcp.servers.<name>]`을 선언하면 워커가 Code Mode에서 `mcp.<name>.<tool>()`로 해당 stdio MCP 서버의 도구를 호출할 수 있으며, 프로필별로 필터링됩니다. 서버는 로컬 운영자만 선언할 수 있습니다. 자세한 내용은 [다운스트림 MCP 서버](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)를 참고하세요.
- 저장소 루트의 `.workbee/RULES.md`는 해시 버전 관리되는 간결한 워커 규칙을 제공합니다(1,500토큰 상한). `AGENTS.md` 및 `skills/` 디렉터리는 기본적으로 공유 프리픽스에 자동 로드되지 않습니다.

## 워크스페이스 구조

- `crates/workbee-core`: 핵심 타입, `PolicyProfile`, 설정/스토리지/GC, `RULES.md`/스킬 로더, 고정 프롬프트 프리픽스, Prefix Hash Guard, Loop Breaker, Telemetry/Transcript v1 스키마.
- `crates/workbee-sandbox`: macOS Seatbelt(`.sb`) 및 Linux Landlock/`rlimit` 샌드박싱, `process_group(0)` 프로세스 트리 정리.
- `crates/workbee-codemode`: 내장 `rquickjs`(QuickJS-NG) 샌드박스, 사전 검사기, MCP(`rmcp`) 브리지, 도구 인덱스.
- `crates/workbee-broker`: 로컬 Unix Domain Socket 브로커, 이중 세마포어, RAM 압박 게이트, RAM 전용 읽기 캐시, Git worktree/GC 관리자.
- `crates/workbee-acp`: 안정적인 ACP v1 에이전트 구현, 경량 stdio shim, `subagent_update` 스트리밍, 선택적 `unstable_protocol_v2` 라우터 훅.
- `crates/workbee-mcp`: 경량 Orchestrator MCP 서버(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`).
- `crates/workbee-cli`: 단일 바이너리 진입점(`workbee`, `workbee mcp`, `workbee --broker`, `workbee init`, `workbee doctor`, `workbee gc`). `cargo-dist`가 `workbee` 이름의 실행 파일을 배포하도록 패키지 이름을 `workbee`로 지정했으며, 디렉터리는 `-cli` 접미사를 유지합니다.

## 개발 및 테스트

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs`는 빌드된 `workbee` 바이너리로 CLI 스모크 테스트를 실행하고, 20개 동시 클라이언트의 단일 브로커 중재, `max_exec_concurrency` 상한 준수, ACP와 MCP의 브로커 공유, `cargo-dist` 단일 바이너리 패키징 계약을 검증합니다.

## 라이선스

MIT OR Apache-2.0 듀얼 라이선스로 배포됩니다.
