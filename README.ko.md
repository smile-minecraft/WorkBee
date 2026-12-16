<div align="center">
  <img src="assets/workbee-color.svg" alt="WorkBee Logo" width="120" height="120" />
  <h1>WorkBee</h1>
  <p><strong>실패-닫힘 OS 샌드박스, QuickJS Code Mode, KV-캐시 거버넌스를 갖춘 단일 바이너리 Rust ACP/MCP 서브에이전트 스웜 하네스.</strong></p>
  <p>
    <a href="https://github.com/smile-minecraft/WorkBee/releases/latest"><img src="https://img.shields.io/github/v/release/smile-minecraft/WorkBee" alt="Latest Release" /></a>
    <a href="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml"><img src="https://github.com/smile-minecraft/WorkBee/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="#라이선스"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0" /></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.95%2B-orange.svg" alt="Rust 1.95+" /></a>
    <a href="llms.txt"><img src="https://img.shields.io/badge/llms.txt-ready-10b981.svg" alt="llms.txt" /></a>
  </p>
  <p>
    <a href="README.md">English</a> | <a href="README.zh-TW.md">繁體中文</a> | <a href="README.zh-CN.md">简体中文</a> | <a href="README.ja.md">日本語</a> | 한국어
  </p>
  <p>
    <a href="#아키텍처">아키텍처</a> ·
    <a href="#워커-모드와-안전-경계">워커 모드</a> ·
    <a href="#빠른-시작">빠른 시작</a> ·
    <a href="#workbee-연동하기">ACP &amp; MCP</a> ·
    <a href="#설정">설정</a> ·
    <a href="docs/integration.md">통합 가이드</a>
  </p>
</div>

WorkBee는 **Claude Code**, **Codex CLI**, **Cursor**, **OpenCode**, **Pi**, **Antigravity**, **T3 Code** 같은 메인 AI 코딩 에이전트 아래에서 동작하는 병렬 워커 실행 계층이며, 그 자체로 대화하는 인터랙티브 챗 에이전트가 아닙니다. 단일 Rust 바이너리로 **ACP v1 에이전트**와 **Orchestrator MCP 서버**를 함께 제공하며, 빠른 모델을 기본 실패-닫힘(fail-closed) OS 샌드박스 안에서 실행해 결정적 KV-캐시 거버넌스, 호스트 리소스 상한, 시스템 디스크 누적 방지를 보장합니다.

## 주요 기능

- **단일 바이너리, 이중 프로토콜 인터페이스**: 하나의 `workbee` 실행 파일이 stdio 기반 ACP v1 에이전트(`workbee`), Orchestrator MCP 서버(`workbee mcp`), 그리고 필요 시 자기 재실행으로 구동되는 공유 로컬 Unix Domain Socket 브로커(`workbee --broker`) 역할을 모두 수행합니다.
- **단일 범용 Worker + `readOnly` 스위치**: 기존의 세 가지 역할(`scout` / `verifier` / `editor`) 분리를 불리언 `readOnly` 스위치와 직교 파라미터(`budget`, `allowPublishPr`, `scopePaths`)로 제어되는 단일 범용 워커로 통합하고, 명령 허용 목록도 `[presets].allow` 하나로 일원화했습니다(기존 `profile` 설정 및 플래그와의 하위 호환성 유지).
- **실패-닫힘 OS 샌드박스**: macOS Seatbelt(`.sb`) 및 Linux Landlock/`rlimit` 격리를 적용하고 `process_group(0)` 프로세스 트리 정리와 정규화 경로 및 `scopePaths` 경계 검사를 수행합니다(`readOnly: true`는 저장소를 읽기 전용으로 잠그고 `session_tmp_dir` 쓰기만 허용하며 worktree 생성과 `tools.publishPr`을 차단합니다).
- **임베디드 Code Mode 샌드박스**: 모델에게는 고정된 두 개의 도구(`search_tools`, `execute_code`)만 노출하고, 내부적으로 `rquickjs`(QuickJS-NG) 기반 사전 검증, 64 MiB / 60초 / 64회 호스트 호출 상한, 출력 스필(output spill), 그리고 **21**개의 내장 호스트 도구를 제공합니다(`readOnly: true`는 **14**개, `readOnly: false` + `allowPublishPr: true`는 **21**개, `allowPublishPr: false`는 **20**개).
- **자율 편집·검증 및 PR 발행 루프**: `readOnly: false` 워커는 격리된 worktree, 재사용된 linked worktree 또는 인플레이스 환경에서 파일 생성·수정·패치·복원·이동·삭제(`tools.writeFile`, `tools.editFile`, `tools.applyPatch`, `tools.gitRestore`, `tools.moveFile`, `tools.deleteFile`), 스필 출력 조회·검색(`tools.readSpill`), 무상태 구조화 진단(`tools.diagnostics`)을 수행하고, 범위·보호 브랜치·민감 경로·커밋 메시지 검증을 거쳐 `tools.publishPr`로 커밋, 푸시, PR 생성까지 완료할 수 있습니다.
- **KV-캐시 거버넌스 및 스마트 컴팩션**: 모드와 무관한 단일 동결 프리픽스(`Block 1` + `Block 1b` + `Block 2` + `Block 3`, `.workbee/RULES.md` 1,500토큰 상한)로 스웜 전체가 하나의 `blake3` `prefix_hash`를 공유하며, `User #1`을 공유도가 높은 항목부터 세션 고유 항목 순으로 정렬합니다. 4-breakpoint 예산 내에서 롤링 및 `[CONTEXT_HANDOFF]` `cache_control` 브레이크포인트를 배치하고, `[compaction].min_prune_reclaim_tokens`(`4096`) 미만의 소규모 Layer 1 프루닝은 지연하며, LLM 요약 시에도 `tools`와 `tool_choice: "none"`을 유지하고, Anthropic `LlmUsage.input`을 총 입력 토큰 기준으로 정규화합니다.
- **호스트 보호 및 제한된 저장소**: I/O(`max_io_concurrency = 32`)와 무거운 로컬 실행(`max_exec_concurrency = 8`) 풀을 분리하고 메모리 압박 시 `min_free_ram_ratio = 0.20`으로 스로틀링하며, macOS `/Volumes/` 마운트 검증과 `workbee gc` 자동 정리를 제공합니다.

## 아키텍처

### 1. 이중 프로토콜 및 공유 브로커 토폴로지

ACP v1 stdio, Orchestrator MCP, CLI 등 모든 클라이언트는 `broker.lock`으로 중재되는 하나의 로컬 Unix Domain Socket 데몬(`workbee --broker`)에 연결하여 호스트 전체 동시성, 메모리 압박 게이트, 공유 읽기 캐시를 함께 사용합니다.

```mermaid
flowchart TB
    subgraph Callers["메인 에이전트 및 운영자"]
        ACPClient["T3 Code / ACP 클라이언트"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["터미널 운영 (workbee run / status / ps)"]
    end

    subgraph Entrypoints["단일 바이너리 (workbee)"]
        ACP["workbee (ACP v1 stdio)"]
        MCP["workbee mcp (고정 4개 도구)"]
        CMD["CLI 하위 명령어"]
    end

    subgraph Broker["공유 로컬 브로커 (workbee --broker · UDS + broker.lock)"]
        Pools["이중 세마포어 (I/O <= 32 · Exec <= 8)"]
        RAM["메모리 압박 게이트 (min_free_ram_ratio = 0.20)"]
        Cache["RAM 전용 읽기 캐시"]
        WT["Git Worktree 및 GC 관리자"]
    end

    subgraph Runtime["범용 워커 및 외부 서비스"]
        Bees["단일 범용 Worker (readOnly: true | false)"]
        LLM["LLM 엔드포인트 (Magpie / Ollama / OpenAI / Anthropic / Gemini)"]
        Storage["제한된 데이터 디렉터리 (telemetry.jsonl · transcripts · spills · worktrees)"]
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

### 2. 단일 워커 Code Mode 및 실패-닫힘 샌드박스 파이프라인

모든 워커는 모드에 관계없이 동일한 동결 프롬프트 프리픽스(`Block 1 + Block 1b + Block 2 + Block 3`)를 공유해 높은 KV-캐시 적중률을 유지하며, 모델에는 `search_tools`와 `execute_code`만 노출합니다. JavaScript는 내장 QuickJS-NG(`rquickjs`)에서 실행되어 `readOnly`, 정규화 `scopePaths`, 실패-닫힘 OS 샌드박스로 보호되는 호스트 도구 브리지로 연결됩니다.

```mermaid
flowchart LR
    Prefix["동결 프롬프트 프리픽스 (Block 1 + Block 1b + Block 2 + Block 3 · blake3 해시 가드)"]
    Model["고속 LLM 루프 (search_tools + execute_code · 롤링 cache_control)"]
    Breaker["루프 브레이커 (반복 오류 시 중단)"]
    JS["rquickjs Code Mode (사전 검증 · 64 MiB · 60s · 64회 호출 · 출력 스필)"]
    Bridge["호스트 도구 브리지 (readOnly: true 14 · readOnly: false 21 · PR 비활성 20)"]
    Sandbox["실패-닫힘 OS 샌드박스 (macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths)"]

    Prefix --> Model
    Model --> JS
    Model -. "반복 실패" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "제한된 출력 / spill 참조" --> JS
    JS -- "단계 결과" --> Model
```

### 3. 병렬 스웜 및 자율 워커 라이프사이클

오케스트레이터는 `bee_spawn`(또는 ACP 세션)으로 서로 겹치지 않는 작업을 분배합니다. `readOnly: true` 워커는 worktree 없이 읽기 전용 샌드박스에서 `cwd`를 탐색·진단하고, `readOnly: false` 워커는 격리된 Git worktree에서 범위 내 파일을 수정·검증한 뒤 필요 시 PR을 열어 메인 에이전트가 리뷰 및 병합할 수 있도록 넘깁니다.

```mermaid
sequenceDiagram
    participant Orchestrator as 메인 에이전트
    participant Broker as WorkBee 브로커
    participant RO as 읽기 전용 워커 (readOnly: true)
    participant RW as 읽기/쓰기 워커 (readOnly: false)
    participant GitHub as 원격 Git / PR

    Orchestrator->>Broker: bee_spawn (병렬 배치 + readOnly + 비중복 scopePaths)
    Broker->>RO: I/O 퍼밋 할당 (읽기 전용 저장소 + session_tmp_dir, worktree 없음)
    Broker->>RW: 격리 Git worktree 및 exec 퍼밋 할당
    RO-->>Broker: 탐색 결과 / 진단 요약 반환
    RW->>RW: OS 샌드박스 내 범위 파일 편집 및 runPreset / diagnostics 실행
    opt allowPublishPr 활성화 시
        RW->>GitHub: tools.publishPr (범위·브랜치·민감 경로 검증 후 push & PR 생성)
    end
    RW-->>Broker: changedFiles, presetRuns, worktree 및 브랜치 반환
    Orchestrator->>Broker: bee_status (batchId)
    Broker-->>Orchestrator: 압축 요약 + 쌍별 mergeConflicts 드라이런 결과
    Orchestrator->>GitHub: 독립 리뷰 후 PR 병합
```

## 워커 모드와 안전 경계

WorkBee는 **단일 범용 Worker**를 불리언 `readOnly` 스위치와 세 가지 직교 파라미터(`budget`, `allowPublishPr`, `scopePaths`)로 제어합니다.

| 모드 | 기본 진입점 | 파일시스템 접근 | 내장 도구 수 | 명령 실행 | Git Worktree | `tools.publishPr` | 외부 네트워크 | 주요 용도 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true` | ACP (`[acp].default_read_only = true`) | 읽기 전용 저장소 (`session_tmp_dir`만 쓰기 가능, 민감 경로 정책 적용) | **14** (읽기·검색·Git 조회 12 + `runPreset` + `diagnostics`) | 통합 `[presets].allow` (쓰기형 git 프리셋 차단) | 없음 | 항상 비활성화 | 기본 차단 (macOS `allow_loopback` 선택 가능) | 코드베이스 탐색, 심볼 검색, diff 리뷰, 테스트·린터 실행 |
| `readOnly: false` | MCP `bee_spawn` (`readOnly` 기본값 `false`) | 읽기/쓰기 (`scopePaths` 내부로 엄격 제한) | **21** (`14` + 쓰기 도구 `6` + `publishPr`; `allowPublishPr` 비활성 시 **20**) | 통합 `[presets].allow` | 격리, linked 재사용 또는 인플레이스 | 선택 사항 (`[permissions]` 및 `allowPublishPr`로 제어) | 샌드박스 내 차단; `publishPr`만 브로커 경유 허용 | 병렬 기능 구현, 리팩터링, 버그 수정 |

**내장 호스트 도구 (21개)** — 동결 프롬프트 프리픽스의 Block 1b에는 모드와 무관하게 모든 내장 도구 시그니처가 동일하게 포함되므로 전체 워커가 단일 KV-캐시 프리픽스 해시를 공유합니다(세부 사양은 [Code Mode Host Tools](docs/integration.md#code-mode-host-tools) 참고).

- **모든 워커 공통 (`readOnly: true` 및 `readOnly: false` — 14개)**: `readFile`, `readFiles`, `searchText`, `getOutline`, `findSymbols`, `listFiles`, `readSkill`, `readSpill`(줄 범위, `tailLines`, 리터럴/정규식 컨텍스트 포함 `query` 검색), `gitStatus`, `gitDiff`, `gitLog`, `gitShow`(지정 `rev`의 커밋 diff 또는 파일 내용 읽기 전용 조회), `runPreset`(통합 `[presets].allow`), `diagnostics`(OS 샌드박스 내 `[presets].allow`를 통한 `cargo`, `tsc`, `ruff`, `mypy`, `go`, `eslint`, `biome`, `gradle`, `mvn`, `swift` 무상태 구조화 진단).
- **쓰기 허용 모드 전용 (`readOnly: false` — +7개, `publishPr` 비활성 시 +6개)**: `gitRestore`(`scopePaths` 내 단일 파일을 커밋 blob에서 안전하게 원자적 복원), `applyPatch`, `editFile`, `writeFile`, `deleteFile`, `moveFile`, `publishPr`(`allowPublishPr`가 `true`일 때만 허용).

> **하위 호환성**: 기존 `profile` 필드(`scout`, `verifier`, `editor`), `[presets].scout|verifier|editor`, `[acp].default_profile|max_profile`, `[limits].scout_max_steps`, `[llm.profiles.*]`, CLI `--default-profile` / `--max-profile` / `--profile`은 지원 중단 경고와 함께 계속 동작합니다(`scout` / `verifier` → `readOnly: true`, `editor` → `readOnly: false`). 동일 요청에서 `readOnly`와 `profile`이 모순되는 경우 명확한 오류로 거부됩니다.

## 빠른 시작

### AI 에이전트에게 WorkBee 설치 맡기기

이미 **Claude Code**, **Codex CLI**, **Cursor**, **OpenCode**, **Antigravity**, **T3 Code**를 사용 중이라면 아래 프롬프트를 복사해 붙여넣기만 하면 OS 감지, 설치, Magpie 또는 기존 LLM 연결, `doctor` 검증 및 에이전트 연동까지 자동으로 처리됩니다.

````text
https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md 지침에 따라 이 머신에 WorkBee를 설치하고 구성해 주세요:
1. 내 OS(macOS, Linux 또는 Windows WSL2; WSL1인 경우 차단하고 업그레이드 안내)를 감지한 뒤 `workbee`를 설치합니다(macOS는 Homebrew, Linux는 shell installer, Windows는 `install-wsl.ps1`).
2. 먼저 Magpie(`magpie status` / `127.0.0.1:3425`)를 확인하여 있으면 `magpie-agent-workbee`(`magpie plugin add npm:magpie-agent-workbee` 또는 로컬 체크아웃의 `./integrations/magpie-agent-workbee`)를 설치해 Magpie 모델이나 `group/*` 라우트를 연결하고, 없으면 Ollama/LM Studio용으로 `workbee init -y --json`을 실행하거나 엔드포인트 및 환경 변수/키 파일 경로를 물어보세요(평문 API 키를 읽거나 출력하지 말고 승인 없이 `sudo`를 실행하지 마세요).
3. `workbee doctor --json`으로 검증하고, 메인 에이전트 설정을 수정하기 전에 동의를 구한 뒤 `workbee connect --write --install-skill`(Windows에서는 `workbee connect --wsl` JSON 출력)을 수행한 다음, `workbee run --read-only --json "Summarize this repository in 3 bullets"`로 스모크 테스트를 실행하세요.
````

전체 에이전트 사양과 안전 수칙은 [docs/agent-install.md](docs/agent-install.md)에서 확인할 수 있습니다.

### 설치

WorkBee는 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest)에서 macOS(`aarch64-apple-darwin`, `x86_64-apple-darwin`) 및 Linux(`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`)용 사전 빌드 바이너리와 `workbee-installer.sh`, `workbee.rb`, `install-wsl.ps1`(`v0.3.1+`), `sha256.sum`을 배포합니다. Homebrew 탭 [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap)은 `macOS arm64` 실기기에서 검증되었으며, CI의 `installer-smoke`(`ubuntu-latest`), `windows-check`, `magpie-plugin-test`가 릴리스 아티팩트와 스크립트를 자동 검증합니다.

| 설치 경로 | 명령어 | 적합한 경우 |
| :--- | :--- | :--- |
| Homebrew (macOS / Linuxbrew) | `brew install smile-minecraft/tap/workbee` | 일상적인 설치 및 `brew upgrade workbee` 업그레이드 |
| Shell 인스톨러 (macOS / Linux) | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Homebrew 없는 Linux/macOS 환경; `$CARGO_HOME/bin`(`~/.cargo/bin`)에 설치되며 재실행으로 업그레이드 |
| Windows 10/11 (WSL2) | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | WSL2 원스텝 PowerShell 설치(`v0.3.1+`, 또는 체크아웃 내 `.\scripts\install-wsl.ps1`) |
| Cargo binstall (`v0.3.1+`) | `cargo binstall workbee` | `cargo-binstall`을 통한 GitHub Release `.tar.gz` 설치 |
| 소스 빌드 | `cargo install --path crates/workbee-cli` | 로컬 저장소에서 직접 빌드 (Rust `>= 1.95` 필요) |

> 릴리스 아티팩트는 `dist-workspace.toml` 기반으로 `cargo-dist`(`0.34.0`)가 `.github/workflows/release.yml`에서 생성합니다. 단일 바이너리 계약을 유지하기 위해 `install-updater`는 비활성화되어 있으므로 업그레이드 시 `brew upgrade workbee` 또는 `workbee-installer.sh` 재실행을 사용하세요.

### 1단계 — `workbee init`(또는 Magpie)으로 설정하기

```sh
workbee init                      # 터미널: Magpie, Ollama, LM Studio 자동 탐지 후 안내
workbee init --preset local       # 로컬 Ollama / LM Studio 모델 (API 키 불필요)
workbee init -y --preset cloud \
  --llm-base-url https://api.example.com/v1 --llm-model fast-coder --llm-api-key-env MY_LLM_KEY
workbee doctor --json
```

`workbee init`은 `~/.config/workbee/config.toml`(또는 `$WORKBEE_CONFIG`)에 통합된 `[llm]`과 `[presets].allow`를 기록하고 데이터 디렉터리(기본 `~/.workbee`, `WORKBEE_DATA_DIR` / `--data-dir`로 변경; macOS `/Volumes/...` 경로는 실제 마운트 지점을 먼저 확인하여 시스템 디스크 쓰기를 방지)를 준비합니다. 로컬 **Magpie** 게이트웨이(`127.0.0.1:3425/v1` 또는 `WORKBEE_MAGPIE_URL`)를 Ollama·LM Studio보다 먼저 탐지하며, API 키 환경 변수는 값 없이 "이름만" 확인해 기록합니다. 프리셋은 `local`, `cloud`, `custom`을 지원하며(기존 `per-role`도 하위 호환 및 지원 중단 경고와 함께 수용), 비대화형 모드(`-y`)에서는 `--llm-protocol`, `--llm-api-key-file`, `--json`을 사용할 수 있습니다. 설정을 저장하기 전 최소 워커로 실제 `execute_code` 스모크 테스트(`--skip-smoke-test`로 건너뛰기 가능)를 실행하며, `workbee doctor`로 플랫폼(WSL1 차단), 샌드박스, `git`, `rg`, `config.toml`(지원 중단 키 점검 포함), LLM 엔드포인트(`--offline`으로 경고 전환), 브로커 상태를 확인합니다.

### Magpie 에이전트 플러그인 (`magpie-agent-workbee`)

[Magpie](https://usemagpie.ai)를 통해 모델을 라우팅한다면 의존성 없는 디스크립터 플러그인 [`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md)를 사용할 수 있습니다.

```sh
magpie plugin add npm:magpie-agent-workbee            # npm에서 설치
magpie plugin add ./integrations/magpie-agent-workbee   # 로컬 저장소에서 설치
magpie workbee group/default                          # 또는 Magpie Agents 페이지에서 선택
magpie workbee disconnect                             # config.toml을 바이트 단위로 복원
```

- **인플레이스 TOML 동기화 및 마스킹**: Magpie가 `~/.config/workbee/config.toml`에 `llm.base_url`, `llm.protocol`(`openai_chat`), `llm.model`, `llm.api_key`를 직접 기록하며(별도 브리지 프로세스나 `magpie.key` 불필요) 연결 해제 시 바이트 단위로 복구합니다. WorkBee는 `Debug`, `config show`, `doctor`, 로그에서 `api_key`를 마스킹합니다(`WORKBEE_LLM_API_KEY`가 항상 우선). `config.toml`은 `0600` 권한으로 유지하세요.
- **Magpie Library 동기화 (`~/.config/workbee/managed/`)**: `managed/AGENTS.md`(마커 줄 제거 후 동결 시스템 프롬프트에 추가), `managed/skills/`(`[rules] skill_dirs` 최우선 심볼릭 링크), `managed/mcp.json`(stdio 및 streamable HTTP 서버)을 동기화합니다. 하이픈이 포함된 서버 이름은 자동 정규화(`mc-asset` → `mc_asset`)되며 기본적으로 `read_only` / `verification`만 노출하고 `mutating` 도구는 차단합니다. 쓰기 가능한 워커(`readOnly: false`)에 권한을 부여하려면 `config.toml`에 `[mcp.policy.<name>]`(`editor_allow_all = true` 또는 `editor_allow = [...]`)를 추가하세요.
- **세션 헤더 및 브로커 재시작**: WorkBee는 `User-Agent: workbee/<version>`과 각 워커 완성 요청에 `X-Magpie-Session: <sessionId>`를 첨부합니다. Magpie에서 변경한 뒤에는 실행 중인 워커가 없을 때 `workbee broker restart`를 실행해 적용하세요.
- **0.3.x에서 업그레이드**: `0.3.x` 상태에서 먼저 `magpie workbee disconnect`를 실행해 `magpie.key`를 제거하고 `workbee config validate` 통과를 확인한 뒤 `0.4.0+`로 업그레이드하세요. 자세한 내용은 [Magpie 통합 문서](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee)를 참고하세요.

### 2단계 — `workbee connect`로 메인 에이전트 연결하기

```sh
workbee connect                        # 미리보기만 출력 (파일 수정 안 함)
workbee connect --write --install-skill
workbee connect --wsl                  # WSL2 내부에서 실행: Windows 측 MCP/ACP 브리지 JSON 출력
workbee connect --remove               # 추가한 항목 제거
```

`workbee connect`는 Claude Code, Codex CLI, Cursor를 자동 감지해 대상 파일(`~/.claude.json`, `~/.codex/config.toml`, `~/.cursor/mcp.json`)에 추가할 MCP 항목을 출력합니다(Gemini CLI, OpenCode, Pi, VS Code는 수동 스니펫 출력). `--write` 사용 시에만 `.bak` 백업 후 `workbee` 항목만 추가하며, `--install-skill`은 `workbee-swarm` 디스패치 가이드를 설치합니다. Windows + WSL2에서는 `workbee connect --wsl [<DISTRO>]`가 WSL 절대 경로를 가리키는 `wsl.exe` 브리지 JSON을 출력합니다(`bash -lc` 미사용).

### 3단계 — 첫 swarm 실행하기

이제 메인 에이전트가 4개의 오케스트레이터 도구(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`)를 사용할 수 있습니다. 단일 범용 Worker로 바로 써볼 수 있는 3가지 60초 패턴:

1. **낯선 저장소 병렬 매핑**: `readOnly: true` 워커 3개를 한 배치로 실행(“진입점 파악”, “테스트 파악”, “빌드/설정 파악”)한 뒤 결과를 종합합니다.
2. **모듈별 병렬 수정**: 모듈마다 서로 겹치지 않는 `scopePaths`와 격리 worktree를 지정해 `readOnly: false` 워커(`bee_spawn` 기본값)를 띄우고, diff와 `presetRuns`를 검증한 뒤 병합합니다.
3. **하나의 diff 다각도 리뷰**: 동일 변경 사항에 여러 `readOnly: true` 워커를 병렬 투입해 `diagnostics`와 서로 다른 관점(정확성, 보안, 테스트)으로 리뷰하고 최종 결론을 내립니다.

터미널에서는 `workbee run --read-only "Summarize this repository"`(쓰기 허용 시 `--read-only` 생략)로 단일 워커를 실행할 수 있습니다.

### 운영 명령어

| 명령어 | 설명 |
| :--- | :--- |
| `workbee status` | **broker → caller → work item → bee** 대화형 TUI 트리. 호출자, pid, `workId`/`projectId`, 모드, 상태, 스텝, 토큰, 프롬프트 표시. `--text`, `--mermaid`, `--html [PATH] [--open]`, `--json` 지원 (브로커 자동 시작 안 함). |
| `workbee ps [-a] [--json]` | 워커 목록을 표 형식으로 출력. |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | 터미널에서 단일 워커를 실행하고 단계를 stderr로 스트리밍 후 결과 출력(`-`는 stdin 입력). Ctrl-C로 취소. |
| `workbee cancel <session>... [--cleanup]` | 실행 중인 워커 세션 취소. |
| `workbee logs [-n 100] [-f]` | `<data_dir>/logs/broker.log` 출력 (`[broker] log_max_mb` 기준 로테이션). |
| `workbee broker status\|start\|stop\|restart [--force]` | 공유 데몬 상태 조회 및 제어. 실행 중 워커가 있으면 `stop`은 `--force` 필요; `restart`로 `config.toml` 반영. |
| `workbee config show\|path\|validate` | 유효 설정, 환경 변수 오버라이드, 설정 지문 확인. `validate`는 알 수 없는 키를 거부. |
| `workbee worktrees list\|diff <session>\|drop <session>` | `readOnly: false` 워커가 남긴 worktree 검토 및 정리 (`diff`는 추적되지 않은 새 파일 포함). |
| `workbee transcripts list\|show <session> [--full]` | 저장된 세션 트랜스크립트 조회. |
| `workbee inspect <session> [--json]` | 단일 세션의 스텝별 토큰, 캐시 적중, 도구 지연, 스필 상세 프로파일링. |
| `workbee usage [--days 7] [--json]` | `telemetry.jsonl` 기반 일별·모델별 토큰 및 추정 비용(`[llm.pricing]` 설정 시) 집계. |
| `workbee bench [--model M] [--read-only] [--cases ...] [--json]` | 격리된 픽스처 저장소에서 모델의 Code Mode, 탐색, 편집, 준수 규칙 적합성 벤치마크. |
| `workbee init [--preset local\|cloud\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--skip-smoke-test] [--json] [-y]` | 초기 설정(1단계): Magpie/Ollama/LM Studio 탐지 및 `execute_code` 스모크 테스트 후 `config.toml` 작성. |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 연결 설정(2단계): MCP 항목 미리보기/적용/제거 또는 WSL2 브리지 JSON 출력. |
| `workbee doctor [--json] [--offline]` | 시스템 진단(1단계): Magpie 연결 상태 및 지원 중단 설정 경고 포함. |
| `workbee gc [--dry-run] [--json]` | 만료된 worktree, 스필, 트랜스크립트 회수 (실행 중인 브로커 소유 세션은 보존). |
| `workbee completions <bash\|zsh\|fish\|…>` | 셸 자동완성 스크립트 출력. |
| `workbee` / `workbee mcp` / `workbee --broker` | ACP v1 stdio 에이전트(기본), Orchestrator MCP 서버, 로컬 브로커 데몬. |

## WorkBee 연동하기

### T3 Code (ACP 에이전트)

T3 Code는 ACP v1 stdio로 통신합니다. 커스텀 에이전트를 `workbee`로 등록하세요(일반 세션을 기본 쓰기 가능하게 하려면 `--default-read-only=false`, 읽기 전용으로 잠그려면 `--require-read-only` 전달):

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

에이전트는 `agentInfo { name: "workbee", version }`을 반환하고, 일반 ACP 클라이언트에서는 실패-닫힘 기본값인 `readOnly = true`(`[acp].default_read_only = true`)로 시작합니다. `readOnly = false` 전환 시에는 기본 `scope_to_cwd = true`, `keep_worktree = true`, `reuse_linked_worktree = true`에 따라 `scopePaths`와 OS 샌드박스 안에서 안전하게 편집하며, `session/update` 스트리밍과 즉각적인 `session/cancel`을 지원합니다. `[acp]` 실행 기본값(`default_read_only`, `require_read_only`, `scope_to_cwd`, `keep_worktree`, `reuse_linked_worktree`)은 대응하는 CLI 플래그나 환경 변수로 재정의할 수 있으며, `session/set_config_option`을 통해 `readOnly`, `budget`(`quick`, `standard`, `deep`), `allowPublishPr`을 전환하거나 단독 줄의 `<!-- workbee: {...} -->` 지시자로 추적 메타데이터 및 `scopePaths` 축소를 전달할 수 있습니다. 쓰기 턴 종료 후에는 유지된 worktree, 브랜치, 커밋, 변경 파일 목록을 일반 텍스트로 함께 보고합니다. `_meta.workbee`는 `readOnly`(및 지원 중단된 `profile`), `scopePaths`, `model`, `projectId`, `workId`, `tags`, `skills`, `useWorktree`, `keepWorktree`, `branchName`, `maxSteps`, `maxContextTokens`, `timeoutSecs`, `allowPublishPr`을 지원하며 `config.toml` 상한에 맞춰 클램핑된 필드를 `_meta.telemetry.clampedFields`로 알립니다.

정적/동적 ACP 등록 예시, Prompt Cache 최적화 세부 사항, 지시자 축소 규칙 및 ACP/MCP 선택 기준은 [통합 가이드](docs/integration.md)를 참고하세요.

### Claude Code / OpenCode / Codex / Pi (Orchestrator MCP)

오케스트레이터 에이전트는 4개의 MCP 도구(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`)로 스웜을 조율합니다. `bee_spawn`의 각 작업은 `readOnly`(기본값 `false`는 쓰기 가능 워커, `true`는 읽기 전용 탐색 및 `diagnostics`)와 `allowPublishPr`(생략 시 기본값 `false`로 오케스트레이터가 직접 통합, `true` 설정 시에만 워커가 PR 발행)를 지정하며 `[permissions] allow_publish_pr = false`로 전역 차단이 가능합니다. `bee_status`에 `batchId`를 넘기면 브로커가 직접 산출한 `changedFiles`, `presetRuns`, `stopDetail`, 쌍별 `mergeConflicts` 드라이런 결과를 포함한 간결한 요약을 반환하며, `outputSchema`를 지정하면 최종 응답을 JSON Schema로 검증합니다(`structuredOutput`). `workbee mcp` 설정 예시:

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

MCP 인터페이스는 이 4개 도구로 엄격히 고정되어 있어 `config.toml` 수정이나 샌드박스 완화, 네트워크 개방 경로가 전혀 노출되지 않습니다.

### 단일 브로커 공유

ACP와 MCP를 막론하고 동일한 런타임 디렉터리(기본 `/tmp/workbee-<uid>`, `WORKBEE_RUNTIME_DIR`로 변경) 위의 모든 클라이언트는 하나의 데몬을 공유합니다. `broker.lock` 중재를 통해 20개 클라이언트가 동시에 실행되어도 브로커는 **1개**만 뜨며, 두 프로토콜은 간섭 없이 병행 동작합니다. `workbee --broker`는 사전 워밍업이나 프로세스 관리자 감독 시에만 직접 실행하세요.

### 독립 실행 및 외부 트래커 연동

WorkBee는 외부 데이터베이스에 의존하지 않고 단독 실행됩니다. SmileWork 같은 외부 트래커는 **단방향**으로만 연동되며, 호출자가 전달한 `workId`, `projectId`, `tags`와 확정 `completedCommit`을 WorkBee가 `<data_dir>/telemetry.jsonl`(`schemaVersion: 1`), `bee_status`, `_meta.telemetry`에 원형 그대로 기록하면 외부 시스템이 `telemetry.jsonl`을 읽기 전용으로 수집합니다. 자세한 내용은 [통합 가이드](docs/integration.md)를 참고하세요.

## 설정

모든 설정은 `config.toml`(`~/.config/workbee/config.toml` 또는 `$WORKBEE_CONFIG`)에 모이며, 알 수 없는 키는 엄격히 거부됩니다. 프로세스 단위 환경 변수 오버라이드도 가능하며 `workbee config show`로 유효 설정과 지문을 확인할 수 있습니다.

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI 호환 엔드포인트; 미설정 시 runner_unavailable 보고
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # 또는 api_key_file / api_key_command
max_retries = 2                         # 전송 오류, 408/409/429, 5xx 시 Retry-After 준수 재시도
stream_idle_timeout_secs = 120
cache_control_mode = "auto"             # "auto" | "anthropic_ephemeral" | "off"

[llm.pricing]                           # 선택 사항: 백만 토큰당 USD 단가 (workbee usage용)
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
default_max_steps = 128                 # 모든 워커 공통 스텝 상한 (0 또는 "unlimited"로 무제한)
daily_token_budget = 5_000_000          # 선택 사항: 일일 토큰 허용 상한

[compaction]
min_prune_reclaim_tokens = 4096         # 회수 예상 토큰이 미만이면 Layer 1 프루닝 지연 (0은 매 턴 실행)

[broker]
idle_timeout_secs = 300                 # 0이면 유휴 종료 비활성화
log_level = "info"
log_max_mb = 5

[acp]
default_read_only = true                # 일반 ACP 클라이언트의 실패-닫힘 기본값
require_read_only = false               # true 시 ACP 프로세스 전체를 읽기 전용으로 고정
carry_turns = 3                         # 후속 턴에 재생할 이전 턴 수 (0은 독립 턴)
```

- **단일 데몬, 단일 설정**: `config.toml` 수정 후에는 `workbee broker restart`로 브로커에 반영하세요.
- `WORKBEE_LLM_BASE_URL` / `WORKBEE_LLM_MODEL`로 `[llm]`을, `WORKBEE_DATA_DIR`로 `storage.data_dir`를, `WORKBEE_RUNTIME_DIR`로 `broker.sock` / `broker.lock` 위치를 재정의할 수 있습니다.
- `WORKBEE_DEFAULT_READ_ONLY`, `WORKBEE_REQUIRE_READ_ONLY`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, `WORKBEE_REUSE_LINKED_WORKTREE`는 `[acp]` 실행 기본값을 재정의합니다(기존 `--default-profile` / `--max-profile`도 지원 중단 경고와 함께 유지).
- `[budgets.quick]`, `[budgets.standard]`, `[budgets.deep]`으로 내장 예산 비율(`1/3`·최소 `8` 스텝, `2/3`, `1x`)을 재정의할 수 있으며 항상 `[limits]` 이하로 클램핑됩니다.
- `[mcp.servers.<name>]`를 통해 stdio 또는 streamable HTTP(`url`) 하위 MCP 서버 도구를 `mcp.<name>.<tool>()`로 Code Mode에 노출할 수 있습니다(`readOnly: true`는 `read_only`와 `verification`만 허용, Magpie 동기화 서버는 `[mcp.policy.<name>]`로 제어). 자세한 내용은 [Downstream MCP Servers](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)를 참고하세요.
- 저장소 루트의 `.workbee/RULES.md`는 해시 버전이 지정된 간결한 워커 규칙(최대 1,500 토큰)을 제공합니다. `AGENTS.md`와 `skills/`는 기본적으로 공유 프리픽스에 자동 로드되지 않습니다.
- Block 1b 공유 프리픽스, `User #1` 안정성 정렬, 4-breakpoint `cache_control`, `[CONTEXT_HANDOFF]` 앵커, `min_prune_reclaim_tokens` 및 Anthropic 토큰 정규화 세부 사항은 [Prompt Cache Architecture & Context Compaction](docs/integration.md#prompt-cache-architecture--context-compaction)을 참고하세요.

## 워크스페이스 구조

- `crates/workbee-core`: 핵심 타입, `read_only` 경계 및 `PolicyProfile` 호환성, 설정·스토리지·GC, `RULES.md`/스킬 로더, 모드 무관 `FrozenPrefix`, `User #1` `DynamicTaskPrompt`, Prefix Hash Guard, Loop Breaker, Telemetry/Transcript v1 스키마.
- `crates/workbee-sandbox`: macOS Seatbelt(`.sb`) 및 Linux Landlock/`rlimit` 샌드박스와 `process_group(0)` 프로세스 트리 정리.
- `crates/workbee-codemode`: 내장 `rquickjs`(QuickJS-NG) 샌드박스, 사전 검증기, MCP(`rmcp`) 브리지, 도구 인덱스.
- `crates/workbee-broker`: 로컬 UDS 브로커, 이중 세마포어, 메모리 압박 게이트, RAM 전용 읽기 캐시, Git worktree/GC 관리, 롤링 `cache_control` 지원 LLM 트랜스포트 및 3계층 컨텍스트 컴팩션.
- `crates/workbee-acp`: 안정판 ACP v1 에이전트 구현, 경량 stdio shim, `subagent_update` 스트리밍, 선택적 `unstable_protocol_v2` 라우터 훅.
- `crates/workbee-mcp`: 경량 Orchestrator MCP 서버(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`).
- `crates/workbee-cli`: 단일 바이너리 진입점(`workbee`, `workbee mcp`, `workbee --broker`, `workbee status`, `workbee run`, `workbee ps`, `workbee broker`, `workbee config`, `workbee init`, `workbee doctor`, `workbee gc`, `workbee bench`). `cargo-dist`가 `workbee` 바이너리로 배포할 수 있도록 패키지 이름을 `workbee`로 두고 디렉터리명에만 `-cli` 접미사를 유지합니다.

### Windows에서는: WSL2 사용

네이티브 Windows 바이너리는 아직 배포되지 않았습니다(실패-닫힘 샌드박스는 macOS Seatbelt 및 Linux Landlock만 지원). Windows에서는 원스텝 PowerShell 인스톨러(`install-wsl.ps1`, `v0.3.1+` 릴리스 포함 또는 체크아웃의 `.\scripts\install-wsl.ps1`)로 **WSL2** 내부에 설치하고 실행하세요:

```powershell
# PowerShell에서 실행 (WSL2가 아직 없으면 먼저 관리자로 실행: wsl --install)
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1`은 `-Distro`, `-Version`, `-SkipDoctor`, `-NonInteractive`를 지원하며, WSL1을 차단(`wsl --set-version <distro> 2` 안내)하고 `sudo` 없이 `curl`·`git`을 검증한 뒤 WSL2 내에 Linux 바이너리를 설치하고 `workbee --version` 및 `workbee doctor --offline`을 확인합니다.

**Windows 측 메인 에이전트**(Claude Code, Cursor, Codex, T3 Code)를 WSL2 내부 WorkBee에 연결하려면 WSL2에서 `workbee connect --wsl [<DISTRO>]`를 실행해 절대 경로를 가리키는 `wsl.exe` 브리지 JSON을 출력해 사용하세요(파일을 직접 수정하지 않으며 `bash -lc`도 사용하지 않습니다). Windows에서 Magpie를 함께 사용한다면 Magpie의 **“Share on local network”** 를 켜거나 `%USERPROFILE%\.wslconfig`에 `networkingMode=mirrored`를 설정하세요.

WSL2 사용 시 제한 사항:

- 워커는 Linux 샌드박스를 통해서만 프리셋을 실행하므로 WSL2 내부에서 Windows `.exe`를 실행할 수 없습니다.
- 데이터 디렉터리와 저장소는 WSL 네이티브 파일시스템(예: `~/`)에 두세요. `/mnt/<drive>/` 경로는 9P 브리지로 인해 매우 느리며 `workbee doctor`가 경고를 출력합니다.
- 네이티브 Windows 지원은 추후 릴리스에서 계획되어 있으며 그전까지는 WSL2가 공식 지원 경로입니다.

## 개발 및 테스트

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs`는 빌드된 `workbee` 바이너리를 대상으로 CLI 스모크 테스트, 20개 클라이언트 동시 실행을 통한 단일 브로커 중재 검증, `max_exec_concurrency` 상한, ACP/MCP 브로커 공유, `cargo-dist` 단일 바이너리 패키징 계약을 검증합니다.

## 라이선스

다음 중 하나의 라이선스 조건에 따라 배포됩니다:

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)
