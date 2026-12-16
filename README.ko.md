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
- **실패-닫힘 OS 샌드박스**: macOS Seatbelt(`.sb`) 및 Linux Landlock/`rlimit` 격리를 적용하고 `process_group(0)` 프로세스 트리 정리와 정규화된 `scopePaths` 경계 검사를 수행하며, 하나의 범용 워커를 `readOnly` 스위치로 전환합니다(`readOnly: true`는 OS 샌드박스가 저장소를 읽기 전용으로 마운트하고 `session_tmp_dir`만 쓰기 가능하며 worktree를 만들지 않고 쓰기 도구를 거부합니다. `readOnly: false`는 읽기 → 편집 → 자기 검증 → 게시의 전체 루프입니다).
- **내장 Code Mode 샌드박스**: 모델에는 `search_tools`와 `execute_code` 두 가지 고정 도구만 노출하며, `rquickjs`(QuickJS-NG)로 실행하고 사전 검증, 64 MiB 메모리 / 60초 타임아웃 / 최대 64회 호스트 호출 상한, 출력 스필, 그리고 모든 모드가 공유하는 **21개** 내장 호스트 도구(읽기 전용 워커 **14개**, 읽기/쓰기 워커 **21개**, `allowPublishPr`가 꺼져 있으면 **20개**)를 제공합니다.
- **읽기/쓰기 워커의 자율 게시**: 읽기/쓰기 워커(`readOnly: false`)는 격리·링크 재사용·인플레이스 작업 공간에서 동작하며 파일 생성·편집·패치 적용·복원·이동·삭제(`tools.writeFile`, `tools.editFile`, `tools.applyPatch`, `tools.gitRestore`, `tools.moveFile`, `tools.deleteFile`), 스필 출력 검사(`tools.readSpill`의 범위·끝부분·리터럴/정규식 검색), `tools.diagnostics`의 상주 없는 구조화 진단, 그리고 `tools.publishPr`로 커밋·기능 브랜치 푸시·PR 생성을 스코프·보호 브랜치·기밀 경로·커밋 메시지 검사와 함께 수행할 수 있습니다. 읽기 전용 워커(`readOnly: true`)에게는 쓰기 절반이 아예 없습니다. OS 샌드박스가 저장소를 읽기 전용으로 마운트하고 `session_tmp_dir`만 쓰기 가능하며, worktree를 만들지 않고 `publishPr`를 거부합니다.
- **Prompt Cache 컨텍스트 거버넌스**: 모든 모드가 같은 고정 프리픽스를 공유합니다 —— Block 1b는 모든 내장 도구 시그니처를 고정 렌더링하므로(`runPreset`은 `preset: string`) 읽기 전용 워커와 읽기/쓰기 워커가 같은 `prefix_hash`와 `prompt_cache_key`를 공유합니다(`[llm] prompt_cache_key_mode = "auto"`). 동적 꼬리인 `User #1`은 안정도가 높은 순서로 정렬되며(`allowed_presets`, `read_only`, 이름순 정렬된 `[EXPLICIT_SKILLS]`가 앞, `[REPO_HEAD]`, `worktree`, `work_id`, `session_id`가 뒤), 롤링 `cache_control` 브레이크포인트(총 4개 이하, 중복 자동 제거)와 Compaction의 `[CONTEXT_HANDOFF]` 앵커가 긴 세션의 적중을 유지합니다. Compaction 요약 요청은 고정 tools schema를 유지하고(`tool_choice: "none"`, 4xx면 한 번만 평문으로 폴백) `[compaction].min_prune_reclaim_tokens`(기본 `4096`) 단위로 일괄 정리합니다. Anthropic의 `LlmUsage.input`은 총 입력 토큰으로 정규화되어 `prompt_cache_read_ratio`가 `[0, 1]`에 정확히 들어옵니다. 또한 `.workbee/RULES.md`(1,500 토큰 상한)를 포함한 바이트 단위로 동일한 프리픽스를 스웜 전체가 공유하며, `blake3` Prefix Hash Guard로 캐시 표류를 감지하고 Loop Breaker로 반복 오류를 차단하며 읽기 전용 적중은 브로커 RAM에서 제공합니다.
- **호스트 보호 및 제한된 스토리지**: I/O(`max_io_concurrency = 32`)와 무거운 로컬 실행(`max_exec_concurrency = 8`) 풀을 분리하고, RAM 압박 시(`min_free_ram_ratio = 0.20`) 실행 허가를 제한하며, macOS `/Volumes/` 마운트 지점 검증과 `workbee gc` 보존 정책을 적용합니다.

## 아키텍처

### 1. 이중 프로토콜 및 공유 브로커 토폴로지

ACP v1 stdio, Orchestrator MCP, CLI 등 모든 클라이언트는 `broker.lock`으로 단일 실행이 중재되는 공유 로컬 Unix Domain Socket 데몬(`workbee --broker`)에 연결되어 호스트 전역 동시성, RAM 압박 게이트, 공유 읽기 캐시를 통합 제어합니다.

```mermaid
flowchart TB
    subgraph Callers["메인 에이전트 및 운영자"]
        ACPClient["T3 Code / ACP 클라이언트"]
        MCPClient["Claude Code / Codex / Cursor / OpenCode / Pi"]
        CLI["터미널 운영자 (workbee run / status / ps)"]
    end

    subgraph Entrypoints["단일 바이너리 (workbee)"]
        ACP["workbee (ACP v1 stdio)"]
        MCP["workbee mcp (고정 4개 도구)"]
        CMD["CLI 하위 명령"]
    end

    subgraph Broker["공유 로컬 Broker (workbee --broker · UDS + broker.lock)"]
        Pools["이중 세마포어 (I/O <= 32 · Exec <= 8)"]
        RAM["RAM 압박 게이트 (min_free_ram_ratio = 0.20)"]
        Cache["RAM 전용 읽기 캐시"]
        WT["Git Worktree 및 GC 관리자"]
    end

    subgraph Runtime["워커 및 외부 서비스"]
        Bees["워커 스웜 (읽기 전용 · 읽기/쓰기)"]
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

각 워커는 높은 KV-캐시 적중률을 위해 고정 프롬프트 프리픽스를 유지하며 모델에는 `search_tools`와 `execute_code`만 노출합니다. JavaScript는 내장 QuickJS-NG(`rquickjs`)에서 실행되며 정규화된 `scopePaths`와 실패-닫힘 OS 샌드박스로 보호되는 호스트 도구를 호출합니다.

```mermaid
flowchart LR
    Prefix["고정 프롬프트 프리픽스 (.workbee/RULES.md <= 1,500 tokens + blake3 Hash Guard)"]
    Model["고속 LLM 루프 (search_tools + execute_code)"]
    Breaker["Loop Breaker (반복 오류 차단)"]
    JS["rquickjs Code Mode (사전 검증 · 64 MiB · 60s · 64회 호스트 호출 · 출력 스필)"]
    Bridge["호스트 도구 브리지 (21개 도구: readFiles · gitShow · gitRestore · editFile · diagnostics · runPreset · publishPr · ...)"]
    Sandbox["실패-닫힘 OS 샌드박스 (macOS Seatbelt .sb / Linux Landlock + rlimit · process_group(0) · scopePaths)"]

    Prefix --> Model
    Model --> JS
    Model -. "반복 실패" .-> Breaker
    JS --> Bridge
    Bridge --> Sandbox
    Sandbox -- "제한된 출력 / 스필 참조" --> JS
    JS -- "단계 결과" --> Model
```

### 3. 병렬 스웜 및 자율 워커 라이프사이클

메인 에이전트가 `bee_spawn`(또는 ACP 세션)으로 겹치지 않는 `scopePaths` 작업을 분배하면, 읽기/쓰기 워커(`readOnly: false`)가 격리된 Git worktree에서 편집과 샌드박스 프리셋 검증을 수행하고, 메인 에이전트가 `bee_status(batchId)`로 요약과 쌍별 `git merge-tree` 충돌 드라이런을 확인한 뒤 리뷰·병합합니다.

```mermaid
sequenceDiagram
    participant Orchestrator as 메인 에이전트
    participant Broker as WorkBee Broker
    participant ReadOnly as 읽기 전용 워커
    participant Worker as 읽기/쓰기 워커
    participant GitHub as 원격 Git / PR

    Orchestrator->>Broker: bee_spawn (병렬 배치 + 비중첩 scopePaths)
    Broker->>ReadOnly: I/O 허가 할당 (읽기 전용)
    Broker->>Worker: 격리 Git worktree + 실행 허가 할당
    ReadOnly-->>Broker: 요약 조사 결과 / 리뷰 판정
    Worker->>Worker: scopePaths 내 파일 편집 + OS 샌드박스 내 runPreset
    opt allowPublishPr 활성화 시
        Worker->>GitHub: tools.publishPr (범위·보호 브랜치·민감 경로 검사 -> push + PR 생성)
    end
    Worker-->>Broker: changedFiles, presetRuns, worktree 및 브랜치
    Orchestrator->>Broker: bee_status (batchId)
    Broker-->>Orchestrator: 요약 + 쌍별 mergeConflicts 드라이런
    Orchestrator->>GitHub: 독립 리뷰 후 PR 병합
```

## 워커 모드와 안전 경계

하나의 범용 워커가 두 가지 모드를 수행합니다 —— 같은 바이너리, 같은 21개의 내장 호스트 도구, 그리고 통합된 `[presets].allow` 명령 허용 목록. `readOnly`, `budget`(`quick` | `standard` | `deep`), `allowPublishPr`(불리언), `scopePaths`는 서로 직교하는 매개변수입니다.

| 모드 | 파일시스템 접근 | 내장 도구 | 명령 실행 | Git Worktree | `tools.publishPr` | 네트워크 송신 | 주요 용도 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `readOnly: true`(ACP에서는 `--default-read-only` / `--require-read-only`로 실패-닫힘) | 읽기 전용(OS 샌드박스가 저장소를 읽기 전용으로 마운트하고 `session_tmp_dir`만 쓰기 가능) | **14**(읽기, 검색, 심볼, 읽기 전용 git과 `gitShow`, `runPreset`, `diagnostics`) | `[presets].allow` 중 쓰기가 필요 없는 명령 | 생성 안 함 | 비활성 | 기본 차단 | 코드베이스 파악, 심볼 검색, 영향 분석, 다각도 diff 리뷰 |
| `readOnly: false`(MCP 기본값) | 읽기/쓰기(쓰기는 `scopePaths` 내로 엄격히 제한) | **21**(읽기 전용 도구 + 범위 제한 쓰기, `gitRestore`, `publishPr`; `allowPublishPr`가 꺼져 있으면 **20**) | `[presets].allow`의 빌드/테스트 프리셋 | 격리, 링크 재사용, 또는 인플레이스 | 선택(`[permissions]`와 `allowPublishPr`가 제어) | 샌드박스에서는 기본 차단, `publishPr`만 브로커가 대행 | 병렬 기능 구현, 리팩터링, 버그 수정 |

**21개 내장 호스트 도구**: 모든 도구 시그니처가 모든 모드가 공유하는 고정 프롬프트 프리픽스에 포함되므로 허용 목록이나 모드를 바꿔도 캐시 프리픽스가 움직이지 않습니다(자세한 동작은 [Code Mode Host Tools](docs/integration.md#code-mode-host-tools)):

- **모든 워커(`readOnly: true`와 `false` — 14개)**: `readFile`, `readFiles`, `searchText`, `getOutline`, `findSymbols`, `listFiles`, `readSkill`, `readSpill`(행 범위, `tailLines`, 리터럴/정규식 `query` 검색과 전후 컨텍스트), `gitStatus`, `gitDiff`, `gitLog`, `gitShow`(읽기 전용 히스토리 커밋 diff 또는 `rev` 시점의 파일 내용), `runPreset`(통합된 `[presets].allow` 허용 목록), `diagnostics`(`cargo`, `tsc`, `ruff`, `mypy`, `go`, `eslint`, `biome`, `gradle`, `mvn`, `swift`의 상주 없는 구조화 검사로 OS 샌드박스 안에서 `PresetAllowlist`가 제어합니다).
- **읽기/쓰기 워커 전용(`readOnly: false`, +7)**: `gitRestore`(`scopePaths` 안에서 안전한 단일 파일 복원: 읽기 전용 blob 읽기 + 원자적 쓰기), `applyPatch`, `editFile`, `writeFile`, `deleteFile`, `moveFile`, 그리고 `allowPublishPr`가 `true`로 결정될 때의 `publishPr`.

**이전 역할 이름도 그대로 쓸 수 있지만 모두 폐기 경고를 출력합니다**: `scout`과 `verifier`는 `readOnly: true`, `editor`는 `readOnly: false`에 대응합니다. MCP `bee_spawn.profile`, ACP의 `profile` 설정 옵션과 `--default-profile` / `--max-profile` 플래그, `[acp] default_profile` / `max_profile`, `[limits].scout_max_steps`, `[llm.profiles.*]`, 그리고 예전 `[presets].scout` / `editor` / `verifier` 목록이 해당합니다.

## 빠른 시작

### AI 에이전트에게 WorkBee 설치 맡기기

이미 **Claude Code**, **Codex CLI**, **Cursor**, **OpenCode**, **Antigravity**, 또는 **T3 Code**를 사용 중이라면 아래 프롬프트를 복사해 붙여넣기만 하세요. 에이전트가 OS를 감지하고 WorkBee를 설치한 뒤 Magpie 또는 기존 LLM 설정을 연결하고 `doctor`로 검증해 스스로 연동까지 마칩니다:

````text
Install and configure WorkBee on this machine by following https://raw.githubusercontent.com/smile-minecraft/WorkBee/main/docs/agent-install.md:
1. Detect my OS (macOS, Linux, or Windows via WSL2; block WSL1 and tell me to upgrade) and install `workbee` (Homebrew on macOS, shell installer on Linux, or `install-wsl.ps1` on Windows).
2. Check for Magpie first (`magpie status` / `127.0.0.1:3425`): if present, install `magpie-agent-workbee` (`magpie plugin add npm:magpie-agent-workbee`, or `./integrations/magpie-agent-workbee` from a local checkout) and wire WorkBee to a Magpie model or `group/*` route; otherwise run `workbee init -y --json` for Ollama/LM Studio or ask me for my endpoint and env-var/file key reference (never paste plaintext API keys or run `sudo` silently).
3. Verify with `workbee doctor --json`, ask before editing my main-agent config via `workbee connect --write --install-skill` (or print `workbee connect --wsl` JSON on Windows), and run a quick `workbee run --read-only --json "Summarize this repository in 3 bullets"` smoke check.
````

에이전트용 전체 설치 명세와 안전 수칙은 [docs/agent-install.md](docs/agent-install.md)를 참고하세요.

### 설치

WorkBee는 [GitHub Releases](https://github.com/smile-minecraft/WorkBee/releases/latest)에서 macOS(`aarch64-apple-darwin`, `x86_64-apple-darwin`) 및 Linux(`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) 사전 빌드 바이너리와 `workbee-installer.sh`, `workbee.rb`, `install-wsl.ps1`(`v0.3.1`부터 포함), `sha256.sum`을 제공합니다. Homebrew tap [`smile-minecraft/homebrew-tap`](https://github.com/smile-minecraft/homebrew-tap)은 macOS arm64 실제 장비에서 검증되었으며, CI(`ubuntu-latest`의 `installer-smoke`)에서도 Linux 릴리스 tarball과 인스톨러(`--version`, `doctor --offline --json`, 설정 없는 ACP `initialize` 핸드셰이크)를 자동 검증하고, `windows-check`(`install-wsl.ps1` 모의 테스트 포함) 및 `magpie-plugin-test`도 함께 실행합니다.

| 설치 경로 | 명령어 | 적합한 경우 |
| :--- | :--- | :--- |
| Homebrew (macOS / Linuxbrew) | `brew install smile-minecraft/tap/workbee` | 일반 설치 및 `brew upgrade workbee` |
| 셸 인스톨러 (macOS / Linux) | `curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh \| sh` | Homebrew가 없는 깨끗한 Linux 또는 macOS 호스트; `$CARGO_HOME/bin`(`~/.cargo/bin`)에 설치, 재실행으로 업그레이드 |
| Windows 10/11 (WSL2) | `irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 \| iex` | PowerShell에서 WSL2로 원스텝 설치(`v0.3.1+` 릴리스에 포함, 또는 로컬 체크아웃에서 `.\scripts\install-wsl.ps1`) |
| Cargo binstall (`v0.3.1+`) | `cargo binstall workbee` | `cargo-binstall`로 GitHub Release 사전 빌드 `.tar.gz` 설치 |
| 소스에서 빌드 | `cargo install --path crates/workbee-cli` | 체크아웃된 저장소에서 로컬 빌드 (Rust `>= 1.95` 필요) |

> 릴리스 아티팩트는 `dist-workspace.toml`을 기반으로 `cargo-dist`(`0.34.0`)가 생성한 `.github/workflows/release.yml`에서 빌드되며, CI는 `dist generate --mode=ci --check`로 워크플로 동기화를 검증합니다. 단일 `workbee` 실행 파일 배포 계약을 유지하기 위해 `install-updater`는 의도적으로 비활성화되어 있으며, 업그레이드는 `brew upgrade workbee` 또는 `workbee-installer.sh` 재실행으로 진행합니다.

### 1단계 — `workbee init`(또는 Magpie)으로 설정하기

```sh
workbee init                      # 터미널: Magpie, Ollama, LM Studio 자동 탐지 후 질문
workbee init --preset local       # 로컬 Ollama/LM Studio 모델, 무료, 키 불필요
workbee init --preset per-role \
  --llm-scout-model 저렴한-모델 --llm-editor-model 중간-모델 --llm-verifier-model 엄격한-모델
workbee doctor --json
```

`workbee init`은 `~/.config/workbee/config.toml`(또는 `$WORKBEE_CONFIG`)에 쓰고 데이터 디렉터리(기본값 `~/.workbee`, `WORKBEE_DATA_DIR` 또는 `--data-dir`로 변경 가능)를 준비합니다. macOS에서는 `/Volumes/...` 경로를 쓰기 전에 실제 마운트 지점인지 검증하므로, 마운트되지 않은 드라이브는 시스템 디스크에 쓰지 않고 실패합니다. 먼저 로컬 **Magpie 게이트웨이**(`127.0.0.1:3425/v1` 또는 `WORKBEE_MAGPIE_URL`)를 최우선으로 탐지하고, 이어서 Ollama(`127.0.0.1:11434`)와 LM Studio(`127.0.0.1:1234`)를 확인해 Magpie 모델과 `group/*` 라우팅 그룹을 구분해 보여주며, 어떤 일반적인 API 키 환경 변수가 설정돼 있는지 이름만으로 보고합니다. 키 값 자체는 절대 읽거나 출력하거나 쓰지 않으며, `[llm]`에는 키 위치(`api_key_env`, `0600` 파일인 `api_key_file`, 또는 `api_key_command`)만 기록합니다. 프리셋은 `local`, `cloud`, `per-role`(`[llm.profiles.scout|editor|verifier]` 작성), `custom`입니다. 비대화형 모드(`-y`)에서는 `--llm-protocol <openai_chat|openai_responses|anthropic_messages|google_gemini>`, `--llm-api-key-file <PATH>`, `--llm-scout-model`, `--llm-editor-model`, `--llm-verifier-model`, `--json`도 지원합니다(평문 키 플래그는 없습니다). 쓰기 전에 init은 선택한 엔드포인트로 실제 `execute_code`(QuickJS `tools.*`) 스모크 테스트를 실행합니다(`--skip-smoke-test`로 건너뛰기 가능). 터미널에서 `--llm-*` 플래그 없이 실행하면(Magpie가 실행 중이면 `magpie plugin add npm:magpie-agent-workbee`를 우선 안내) 엔드포인트를 묻고, 터미널이 없는데 `-y`도 없으면 명확한 오류로 종료합니다. 이어지는 `workbee doctor`는 플랫폼(WSL1 차단), 샌드박스 백엔드, `git`, `rg`, 실행 파일, 설정, 데이터 디렉터리, LLM 엔드포인트(오프라인 Magpie 게이트웨이 진단 포함, `--offline`은 경고로 표시), 실행 중인 브로커를 검증합니다.

### Magpie 에이전트 플러그인 (`magpie-agent-workbee`)

[Magpie](https://usemagpie.ai)를 사용 중이라면 WorkBee에 내장된 무의존성 디스크립터 플러그인([`integrations/magpie-agent-workbee/`](integrations/magpie-agent-workbee/README.md))을 바로 쓸 수 있습니다:

```sh
magpie plugin add npm:magpie-agent-workbee          # npm에서 설치
magpie plugin add ./integrations/magpie-agent-workbee # 로컬 저장소 체크아웃에서 설치
magpie workbee group/default                        # 또는 Magpie Agents 페이지에서 모델/라우트 그룹 선택
magpie workbee disconnect                           # config.toml을 바이트 단위로 복원
```

- **인플레이스 TOML 쓰기 및 `api_key` 마스킹**: Magpie 0.4.0은 `~/.config/workbee/config.toml`에 `llm.base_url`, `llm.protocol`(`openai_chat`), `llm.model`, 게이트웨이 `llm.api_key`를 직접 기록하며(브리지 프로세스나 `selection.json`, `state.json`, `magpie.key` 없음), 연결 해제 시 수정 전 바이트를 그대로 복원합니다. WorkBee는 `Debug`, `config show`, `doctor`, 로그에서 `api_key`를 항상 마스킹하며(`WORKBEE_LLM_API_KEY` 환경 변수가 계속 우선함), `config.toml`은 `0600` 권한으로 유지하는 것이 좋습니다.
- **Magpie Library 동기화 (`~/.config/workbee/managed/`)**: Magpie는 선택한 항목을 `managed/AGENTS.md`(마커 주석 제거 후 고정 시스템 프롬프트 뒤에 추가), `managed/skills/`(심볼릭 링크로 `[rules] skill_dirs` 맨 앞에 추가), `managed/mcp.json`(stdio 및 streamable HTTP 서버 지원)으로 동기화합니다. 하이픈 등이 포함된 서버 이름은 자동 정규화되며(예: `mc-asset` → `mc_asset`), 기본값으로 **읽기 전용 모드(`readOnly: true`)에게만** 노출됩니다. 읽기/쓰기 워커(`readOnly: false`)에게 도구를 허용하려면 `config.toml`에 `[mcp.policy.<name>]`을 추가하세요(`editor_allow_all = true` 또는 `editor_allow = ["tool_name"]`; 키 이름은 호환성을 위해 기존 `editor` 접두사를 유지합니다).
- **세션 헤더 및 브로커 재시작**: WorkBee는 HTTP 요청에 `User-Agent: workbee/<version>`을 보내고, 각 bee의 완료 요청(재시도 및 컴팩션 요약 포함)에 `X-Magpie-Session: <sessionId>`를 붙입니다. Magpie에서 동기화한 뒤에는 실행 중인 bee가 끝난 다음 `workbee broker restart`를 실행해야 새 설정이 반영됩니다.
- **0.3.x에서 업그레이드**: **0.3.x가 설치된 상태에서 먼저** `magpie workbee disconnect`를 실행해 구형 브리지가 `[llm]`을 복원하고 `magpie.key`를 삭제하도록 한 뒤, `workbee config validate` 통과를 확인하고 0.4.0을 설치해 다시 연결하세요. 이미 먼저 업그레이드한 경우의 수동 정리 절차는 [통합 가이드의 Magpie 섹션](docs/integration.md#magpie-agent-plugin-magpie-agent-workbee)을 참고하세요.

### 2단계 — `workbee connect`로 메인 에이전트 연결하기

```sh
workbee connect                        # 미리보기: 대상만 출력, 아무것도 쓰지 않음
workbee connect --write --install-skill
workbee connect --wsl                  # WSL2 내부 실행: Windows 측 MCP/ACP 브리지 JSON 출력
workbee connect --remove               # 항목 다시 제거
```

`workbee connect`는 이 장비의 Claude Code, Codex CLI, Cursor를 탐지하고 각 메인 에이전트에 추가할 MCP 항목과 대상 파일(`~/.claude.json`, `~/.codex/config.toml`, `~/.cursor/mcp.json`)을 출력합니다. 다른 메인 에이전트(Gemini CLI, OpenCode, Pi, VS Code)에는 수동 설정을 출력합니다. 파일을 건드리는 것은 `--write`일 때뿐이며, 원본 파일을 먼저 백업하고 `workbee` 항목만 추가해 나머지 설정의 바이트는 바꾸지 않습니다. `--install-skill`을 주면 `workbee-swarm` 디스패치 가이드도 에이전트의 스킬 디렉터리에 설치됩니다 — 언제 bee를 파견하고, 언제 직접 일하고, `bee_status`로 어떻게 수렴하는지를 안내합니다. Windows WSL2 환경에서는 WSL2 안에서 `workbee connect --wsl [<DISTRO>]`를 실행하면 `wsl.exe`가 WSL 내부 절대 바이너리 경로를 직접 호출하는 Windows 측 MCP/ACP 브리지 JSON을 출력합니다(`bash -lc` 미사용, 파일 쓰기 없음).

### 3단계 — 첫 swarm 실행하기

이제 메인 에이전트는 네 가지 오케스트레이터 도구(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`)를 볼 수 있습니다. 60초에 재현할 수 있는 패턴 세 가지:

1. **낯선 프로젝트 지도 그리기** — `scopePaths`가 겹치지 않는 읽기 전용 워커(`readOnly: true`) 세 마리를 한 번에 띄우고("진입점 그리기", "테스트 배치 그리기", "빌드와 설정 그리기"), 전부 돌아오면 지도를 이어 붙이기.
2. **모듈별로 나눠 고치기** — 모듈마다 읽기/쓰기 워커(`readOnly: false`) 한 마리씩, 파일 범위와 브랜치를 나눠 띄우고, 각 diff를 검토하고 검증을 다시 돌린 뒤 병합하기.
3. **같은 diff를 여러 관점으로 리뷰하기** — 같은 diff에 대해 관점(정확성, 보안, 테스트)이 다른 읽기 전용 워커(`readOnly: true`)들을 병렬로 실행하고, 최종 판단은 직접 종합하기.

터미널에서는 `workbee run "이 저장소 요약해줘"`로 bee 한 마리를 실행할 수 있습니다.

### 운영 명령어

| 명령어 | 설명 |
| :--- | :--- |
| `workbee status` | **브로커 → 호출자 → 작업 항목 → bee** 대화형 TUI 트리. 각 bee를 어떤 오케스트레이터(ACP/MCP 핸드셰이크의 클라이언트 이름, pid, 이를 실행한 프로세스)가 불러냈는지, 어떤 `workId`/`projectId`에서 일하는지, 프로필·상태·단계·토큰·프롬프트를 보여 줍니다. `c`는 선택한 bee 취소, `m`은 Mermaid 페이지 열기, `a`는 종료된 bee 표시 전환입니다. `--text`, `--mermaid`, `--html [PATH] [--open]`, `--json`은 터미널 없이 같은 트리를 출력합니다. HTML 페이지는 Mermaid를 jsDelivr CDN에서 불러오므로 오프라인에서는 다이어그램 소스와 표만 표시됩니다. 브로커를 시작하지 않습니다. |
| `workbee ps [-a] [--json]` | 같은 bee를 표로 나열합니다. |
| `workbee run "<task>" [--read-only --keep-worktree --scope 'src/**' --work-id W-1]` | 터미널에서 bee 하나를 실행하고 단계를 stderr로 스트리밍하며 결과를 출력합니다(`-`는 stdin에서 작업을 읽음). Ctrl-C로 취소합니다. |
| `workbee cancel <session>... [--cleanup]` | 실행 중인 bee를 취소합니다. |
| `workbee logs [-n 100] [-f]` | 데몬 로그 `<data_dir>/logs/broker.log`(`[broker] log_max_mb`에서 회전)를 출력합니다. |
| `workbee broker status\|start\|stop\|restart [--force]` | 공유 데몬을 확인하거나 제어합니다. bee가 실행 중이면 `stop`은 거부하며 `--force`로 취소할 수 있고, `restart`는 `config.toml` 변경을 적용합니다. |
| `workbee config show\|path\|validate` | 적용 중인 설정과 출처, 환경 변수 재정의, 지문을 출력합니다. 검증 시 알 수 없는 키를 거부합니다. |
| `workbee worktrees list\|diff <session>\|drop <session>` | 읽기/쓰기 워커(`readOnly: false`)가 남긴 worktree를 검토하고 삭제합니다(`diff`는 커밋되지 않은 파일과 새 파일도 포함하며, 실행 중인 bee의 `drop`은 거부). |
| `workbee transcripts list\|show <session> [--full]` | 저장된 세션 트랜스크립트를 읽습니다. |
| `workbee inspect <session> [--json]` | 단일 세션의 토큰, 캐시 적중, 도구 지연, 스필을 단계별로 프로파일링합니다. 브로커를 시작하지 않습니다. |
| `workbee usage [--days 7] [--json]` | `telemetry.jsonl`에서 일별·모델별 토큰을 집계하고, `[llm.pricing]`이 있으면 예상 비용도 표시합니다. |
| `workbee init [--preset local\|cloud\|per-role\|custom] [--llm-protocol P] [--llm-api-key-file PATH] [--llm-scout-model M --llm-editor-model M --llm-verifier-model M] [--skip-smoke-test] [--json] [-y]` | 설정(위 1단계): Magpie, Ollama, LM Studio를 우선 탐지하고 `execute_code` 실측 후 `config.toml`을 작성합니다. |
| `workbee connect [--write] [--remove] [--install-skill] [--wsl [<DISTRO>]]` | 연결(위 2단계): Claude Code, Codex CLI, Cursor의 `workbee` MCP 항목 미리보기/쓰기/제거 또는 Windows WSL2 브리지 JSON 출력. |
| `workbee doctor [--json] [--offline]` | 진단(위 1단계), Magpie 게이트웨이 점검 포함. |
| `workbee gc [--dry-run] [--json]` | 오래된 worktree, 남은 스필, 만료된 트랜스크립트를 회수합니다. 실행 중인 브로커가 보유한 세션은 건드리지 않습니다. |
| `workbee completions <bash\|zsh\|fish\|…>` | 셸 자동 완성 스크립트를 출력합니다. |
| `workbee` / `workbee mcp` / `workbee --broker` | stdio ACP v1(기본), Orchestrator MCP 서버, 브로커 데몬(보통 필요할 때 자동 시작). |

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

에이전트는 `agentInfo { name: "workbee", version }`을 보고하고 세션의 기본 모드를 읽기/쓰기(`readOnly: false`, `scope_to_cwd = true`, `keep_worktree = true`, `reuse_linked_worktree = true`)로 설정하여 쓰기를 `scopePaths`(기본값 `cwd`)와 OS 샌드박스로 제한하며, 단계별 `session/update` 진행 상황을 스트리밍하고 `session/cancel`을 즉시 처리합니다(엄격한 읽기 전용 에이전트로 등록하려면 `--require-read-only`를 사용하세요). 범용 ACP 클라이언트의 실행 기본값은 `config.toml`의 `[acp]` 섹션(`default_read_only`, `require_read_only`, `scope_to_cwd`, `keep_worktree`, `reuse_linked_worktree`)에서 설정하며, `--default-read-only`, `--require-read-only`, `--scope-to-cwd`, `--keep-worktree`, `--reuse-linked-worktree`(또는 `WORKBEE_DEFAULT_READ_ONLY`, `WORKBEE_REQUIRE_READ_ONLY`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, `WORKBEE_REUSE_LINKED_WORKTREE`)로 등록별로 덮어써 역할별 엔트리를 등록하거나, `session/set_config_option`으로 `readOnly`과 `budget`(`quick`, `standard`, `deep`)을 전환하고, 독립된 줄에 둔 비승격 `<!-- workbee: {...} -->` 디렉티브로 추적 정보와 쓰기 범위 축소를 전달할 수 있습니다(오케스트레이터가 앞에 자체 지시문을 붙여도 동작합니다). 각 읽기/쓰기 워커(`readOnly: false`) 턴이 끝나면 유지된 worktree, 브랜치, 커밋, 변경 파일을 일반 텍스트로도 보고합니다. 워커는 `tools.publishPr`로 명시적으로 커밋·브랜치 푸시·PR 생성을 수행할 수도 있습니다. `_meta.workbee`는 `readOnly`, `scopePaths`, `model`, `projectId`, `workId`, `tags`, `skills`, `useWorktree`, `keepWorktree`, `branchName`, `maxSteps`, `maxContextTokens`, `timeoutSecs`를 지원하며, 모든 상한은 `config.toml` 기준으로 클램핑되어 축소된 항목은 `_meta.telemetry.clampedFields`로 반환됩니다.

`workbee-scout` / `workbee-verifier` / `workbee-editor` 등록 예시, 단일 동적 등록, 디렉티브 축소 규칙, ACP와 `bee_spawn` MCP 선택 기준은 영문 [통합 가이드](docs/integration.md)를 참고하세요.

### Claude Code / OpenCode / Codex / Pi (Orchestrator MCP)

오케스트레이터 에이전트는 4개의 MCP 도구(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`)를 통해 스웜을 디스패치합니다. 각 `bee_spawn` 작업은 `allowPublishPr`로 비가 직접 PR을 발행할 권리를 정합니다. 생략하면 기본값 `false`라 MCP 읽기/쓰기 워커(`readOnly: false`)는 깨끗한 worktree와 브랜치만 남기고, 오케스트레이터가 직접 commit, push, PR 생성을 수행합니다(비가 직접 발행해야 할 때만 `true`로 설정하세요). `config.toml`의 `[permissions] allow_publish_pr = false`는 모든 전송의 상한이며, ACP 세션은 기본적으로 발행할 수 있지만 `_meta.workbee.allowPublishPr`, 세션 설정 옵션, 프롬프트 디렉티브로 끌 수 있습니다. 완료된 스웜을 모으려면 `bee_status`를 `batchId`로 조회하세요. 기본값은 비마다 한 줄인 compact 요약(broker가 계산한 `changedFiles`, `presetRuns`, 중단 이유, 쌍별 `mergeConflicts` 드라이런)을 반환하고, `sessionIds` 조회는 기존처럼 full을 유지합니다. 작업에 선택 사항인 `outputSchema`를 지정하면 비의 최종 답변이 검증된 JSON(`structuredOutput`)이 됩니다. `workbee mcp`를 설정하세요:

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

모든 설정은 `config.toml`(`~/.config/workbee/config.toml` 또는 `WORKBEE_CONFIG`)에 있습니다. 알 수 없는 키는 거부되므로 오타가 조용히 무시되지 않고 오류가 납니다. 환경 변수는 프로세스별 재정의로 계속 쓸 수 있으며, `workbee config show`로 활성화된 재정의를 확인할 수 있습니다.

```toml
[llm]
base_url = "http://127.0.0.1:4000/v1"   # OpenAI-compatible; without it bees report runner_unavailable
model = "fast-coder"
api_key_env = "MY_LLM_KEY"              # or api_key_file = "~/.config/workbee/llm.key"
                                        # or api_key_command = ["security", "find-generic-password", "-s", "llm", "-w"]
max_retries = 2                         # transport errors, 408/409/429 and 5xx, honouring Retry-After
stream_idle_timeout_secs = 120

[llm.profiles.editor]                   # 레거시 역할별 라우팅(scout / verifier / editor). 계속 파싱하며 폐기 경고를 출력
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
allow = ["rg", "git status", "git diff", "git log", "cargo test", "cargo clippy", "bun test"]  # 모든 워커가 공유하는 허용 목록

[acp]
carry_turns = 3                         # earlier ACP turns replayed into a follow-up (0 = independent turns)
default_read_only = false               # 클라이언트가 `readOnly`도 `_meta.workbee`도 지정하지 않았을 때의 기본 모드
require_read_only = false               # 이 프로세스의 모든 세션을 `readOnly: true`로 고정하고 읽기/쓰기 요청을 거부
```

- **데몬 하나, 설정 하나.** 모든 클라이언트는 하나의 브로커를 공유하고, 브로커는 시작할 때 불러온 설정을 사용하며 그 지문을 보고합니다. 자신의 설정과 다른 클라이언트는 경고를 남기고, `workbee status`, `workbee broker status`, `workbee doctor`에도 표시됩니다. `config.toml`을 고친 뒤에는 `workbee broker restart`를 실행하세요.
- `WORKBEE_LLM_BASE_URL`과 `WORKBEE_LLM_MODEL`은 `[llm] base_url`／`model`을, `WORKBEE_DATA_DIR`은 `storage.data_dir`(둘 다 없으면 `~/.workbee`)을, `WORKBEE_RUNTIME_DIR`은 `broker.sock`과 `broker.lock`이 있는 `/tmp/workbee-<uid>`를 재정의합니다.
- `WORKBEE_DEFAULT_READ_ONLY`, `WORKBEE_REQUIRE_READ_ONLY`, `WORKBEE_SCOPE_TO_CWD`, `WORKBEE_KEEP_WORKTREE`, `WORKBEE_REUSE_LINKED_WORKTREE`는 `config.toml`의 `[acp]` ACP 실행 기본값을 덮어씁니다(`--default-read-only`, `--require-read-only`, `--scope-to-cwd`, `--keep-worktree`, `--reuse-linked-worktree`와 동일).
- `config.toml`의 `[budgets.quick]`, `[budgets.standard]`, `[budgets.deep]`은 기본 예산 비율(`1/3`·최소 8단계 하한, `2/3`, `1x`)을 재정의하며 항상 `[limits]` 상한 내로 클램핑됩니다.
- `config.toml`에 `[mcp.servers.<name>]`을 선언하면 워커가 Code Mode에서 `mcp.<name>.<tool>()`로 해당 stdio 또는 streamable HTTP(`url`) MCP 서버의 도구를 호출할 수 있으며, `readOnly` 모드별로 필터링됩니다(Magpie `managed/mcp.json`에서 가져온 서버의 읽기/쓰기 워커 권한은 `[mcp.policy.<name>]`으로 제어). 서버는 로컬 운영자만 선언·허용할 수 있습니다. 자세한 내용은 [다운스트림 MCP 서버](docs/integration.md#downstream-mcp-servers-in-code-mode-mcpservers)를 참고하세요.
- 저장소 루트의 `.workbee/RULES.md`는 해시 버전 관리되는 간결한 워커 규칙을 제공합니다(1,500토큰 상한). `AGENTS.md` 및 `skills/` 디렉터리는 기본적으로 공유 프리픽스에 자동 로드되지 않습니다.

## 워크스페이스 구조

- `crates/workbee-core`: 핵심 타입, `PolicyProfile`, 설정/스토리지/GC, `RULES.md`/스킬 로더, 고정 프롬프트 프리픽스, Prefix Hash Guard, Loop Breaker, Telemetry/Transcript v1 스키마.
- `crates/workbee-sandbox`: macOS Seatbelt(`.sb`) 및 Linux Landlock/`rlimit` 샌드박싱, `process_group(0)` 프로세스 트리 정리.
- `crates/workbee-codemode`: 내장 `rquickjs`(QuickJS-NG) 샌드박스, 사전 검사기, MCP(`rmcp`) 브리지, 도구 인덱스.
- `crates/workbee-broker`: 로컬 Unix Domain Socket 브로커, 이중 세마포어, RAM 압박 게이트, RAM 전용 읽기 캐시, Git worktree/GC 관리자.
- `crates/workbee-acp`: 안정적인 ACP v1 에이전트 구현, 경량 stdio shim, `subagent_update` 스트리밍, 선택적 `unstable_protocol_v2` 라우터 훅.
- `crates/workbee-mcp`: 경량 Orchestrator MCP 서버(`bee_spawn`, `bee_status`, `bee_cancel`, `bee_broker_info`).
- `crates/workbee-cli`: 단일 바이너리 진입점(`workbee`, `workbee mcp`, `workbee --broker`, `workbee status`, `workbee run`, `workbee ps`, `workbee broker`, `workbee config`, `workbee init`, `workbee doctor`, `workbee gc`). `cargo-dist`가 `workbee` 이름의 실행 파일을 배포하도록 패키지 이름을 `workbee`로 지정했으며, 디렉터리는 `-cli` 접미사를 유지합니다.

### Windows에서는: WSL2 사용

네이티브 Windows 바이너리는 **아직 게시되지 않았습니다**. fail-closed 샌드박스는 macOS Seatbelt와 Linux Landlock뿐입니다. Windows에서는 공식 원스텝 PowerShell 스크립트(`install-wsl.ps1`, `v0.3.1+` 릴리스에 첨부되거나 저장소 체크아웃에서 `.\scripts\install-wsl.ps1` 실행)로 **WSL2 안**에 WorkBee를 설치하고 실행하세요:

```powershell
# PowerShell에서 실행 (WSL2가 아직 없으면 먼저 관리자로 실행: wsl --install)
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

`install-wsl.ps1`은 `-Distro`, `-Version`, `-SkipDoctor`, `-NonInteractive`를 지원하며, WSL1 배포판을 차단(`wsl --set-version <distro> 2` 안내)하고 `sudo`를 실행하지 않은 채 `curl`과 `git`을 확인한 뒤 WSL2 안에 Linux 바이너리를 설치하고 `workbee --version`과 `workbee doctor --offline`을 검증합니다.

**Windows 측 메인 에이전트**(Claude Code, Cursor, Codex, T3 Code)를 WSL2 내부 WorkBee에 연결하려면 WSL2 안에서 `workbee connect --wsl [<DISTRO>]`를 실행하세요. `wsl.exe`가 WSL 내부 절대 바이너리 경로를 직접 호출하는 MCP/ACP 브리지 JSON을 출력합니다(`bash -lc`를 거치지 않으므로 `.bashrc` 출력이 stdio JSON-RPC를 깨뜨리지 않으며, 출력만 하고 파일은 쓰지 않습니다). Windows의 Magpie를 WSL2 내부 WorkBee에서 사용하려면 Magpie의 "Share on local network"를 켜거나 `%USERPROFILE%\.wslconfig`에 `networkingMode=mirrored`를 설정하세요.

`workbee doctor`는 가장 먼저 플랫폼을 검증합니다. WSL1은 차단 실패입니다(네임스페이스가 없어 Landlock이 동작하지 않음). WSL2는 통과합니다.

WSL2 내부 제한:

- 워커는 Linux 샌드박스를 통해서만 프리셋을 실행할 수 있으며, WSL2 안에서 Windows 실행 파일(`.exe`)을 호출할 수 없습니다.
- 데이터 디렉터리와 저장소는 WSL 네이티브 파일시스템(예: `~/` 아래)에 두세요. `/mnt/<drive>/` 아래의 git worktree와 파일 I/O는 9P 브리지를 거쳐 매우 느립니다. `workbee doctor`는 데이터 디렉터리나 현재 저장소가 거기에 있으면 경고합니다.
- 네이티브 Windows 지원은 이후 릴리스에서 예정되어 있습니다. 그 전까지 Windows에서는 WSL2가 공식 지원 경로입니다.

## 개발 및 테스트

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --bin workbee
```

`tests/swarm_stress.rs`는 빌드된 `workbee` 바이너리로 CLI 스모크 테스트를 실행하고, 20개 동시 클라이언트의 단일 브로커 중재, `max_exec_concurrency` 상한 준수, ACP와 MCP의 브로커 공유, `cargo-dist` 단일 바이너리 패키징 계약을 검증합니다.

## 라이선스

이 프로젝트는 MIT 또는 Apache-2.0 듀얼 라이선스이며, 둘 중 하나를 선택할 수 있습니다:

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)