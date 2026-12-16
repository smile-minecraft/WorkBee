# WorkBee Agent-First Installation & Onboarding Spec

This document is the authoritative, machine-friendly installation specification for AI coding agents (**Claude Code**, **Codex CLI**, **Cursor**, **OpenCode**, **Antigravity**, **T3 Code**) setting up **WorkBee** on a user's machine.

Follow the steps in order. Stop and ask the user only when a required decision or secret reference is missing, or before modifying user-owned configuration files outside `~/.config/workbee/` and `~/.workbee/`.

---

## Mandatory Safety Redlines

1. **Never handle plaintext API keys.**
   - Never read, print, echo, log, or paste API key values from `.env`, shell history, or chat into commands or files.
   - `workbee init` intentionally has **no** plaintext key flag. It accepts only `--llm-api-key-env <VAR>` or `--llm-api-key-file <PATH>` (a `0600` key file; `init` never reads the file).
   - When probing environment variables, check only whether a variable name is non-empty (`[ -n "${VAR:-}" ]`), never print its value.
2. **Never run `sudo` silently.**
   - Do not escalate privileges (`sudo`, UAC) without explicit user approval.
   - If prerequisites inside WSL2 (`curl`, `git`) or system packages are missing, report the exact install command and ask the user to run it or confirm.
3. **Never overwrite existing user configurations silently.**
   - Never pass `workbee init --force` over an existing `~/.config/workbee/config.toml` unless the user explicitly asks to replace it.
   - Never run `workbee connect --write` (which edits `~/.claude.json`, `~/.codex/config.toml`, `~/.cursor/mcp.json`) without first previewing `workbee connect` and obtaining user consent.
4. **Never touch protected branches.**
   - WorkBee `readOnly: false` sessions isolate changes in worktrees by default; never commit or push directly to `main` or `master`.

---

## Step 0 — Detect OS, Architecture, and Existing Installation

Run a quick read-only probe first:

```sh
command -v workbee && workbee --version || echo "workbee: not installed"
uname -s
uname -m
```

If you are running natively on **Windows** (PowerShell / cmd, not inside WSL):

```powershell
$PSVersionTable.PSVersion
wsl.exe -l -v
```

### Decision Tree

| Detected environment | Route to follow |
| :--- | :--- |
| `Darwin` (`arm64` / `x86_64`) | **macOS** in Step 1 |
| `Linux` (`x86_64` / `aarch64`), not WSL | **Linux** in Step 1 |
| `Linux` inside WSL (`grep -qi microsoft /proc/version` or `$WSL_DISTRO_NAME` is set) | Verify WSL2 (`wsl.exe -l -v` from Windows, or `workbee doctor` after install). WSL1 is unsupported (Landlock requires Linux namespaces); instruct the user to upgrade via `wsl --set-version <distro> 2` in PowerShell, then use **Linux** in Step 1 |
| Native **Windows** (PowerShell) | **Windows (WSL2)** in Step 1 |

---

## Step 1 — Install the `workbee` Binary

Skip to Step 2 if `workbee --version` already succeeds and meets the required version (`>= 0.5.0` for the unified worker + Prompt Cache flow below).

### macOS (`arm64` / `x86_64`)

Prefer Homebrew when `brew` is available:

```sh
brew install smile-minecraft/tap/workbee
```

To upgrade an existing Homebrew install:

```sh
brew upgrade workbee
```

Fallback if Homebrew is unavailable:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh | sh
```

Other routes:
- `cargo binstall workbee` (downloads the prebuilt `.tar.gz` release asset starting with `v0.3.1+`)
- `cargo install --path crates/workbee-cli` (from a local repo checkout; requires Rust `>= 1.95`)

### Linux (`x86_64` / `aarch64`, `gnu` / `musl`)

Prefer the official shell installer (installs into `${WORKBEE_INSTALL_DIR:-${CARGO_HOME:-$HOME/.cargo}/bin}`):

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/smile-minecraft/WorkBee/releases/latest/download/workbee-installer.sh | sh
```

To upgrade a shell-installed binary, re-run the installer command above (`cargo-dist` `install-updater` is intentionally disabled so releases stay a single `workbee` binary).

Fallbacks:
- Homebrew / Linuxbrew: `brew install smile-minecraft/tap/workbee`
- `cargo binstall workbee` (available with `v0.3.1+` release assets)
- From source: `cargo install --path crates/workbee-cli` (requires Rust `>= 1.95`)

Ensure the install directory is on `PATH`:

```sh
export PATH="${WORKBEE_INSTALL_DIR:-${CARGO_HOME:-$HOME/.cargo}/bin}:$PATH"
workbee --version
```

### Windows 10/11 (via WSL2)

Native Windows binaries are not published yet; WorkBee runs inside **WSL2** (providing Linux Landlock/`rlimit` sandboxing).

From a Windows PowerShell prompt, run the official non-interactive WSL2 installer (ships as the `install-wsl.ps1` release asset in `v0.3.1+`, or from `scripts/install-wsl.ps1` in a repo checkout):

```powershell
irm https://github.com/smile-minecraft/WorkBee/releases/latest/download/install-wsl.ps1 | iex
```

For agent-driven or parameterized installs, download `install-wsl.ps1` first or run `.\scripts\install-wsl.ps1` with explicit switches:

```powershell
.\install-wsl.ps1 -NonInteractive                 # default WSL2 distro
.\install-wsl.ps1 -Distro Ubuntu-24.04 -Version v0.3.1 -NonInteractive
```

Supported parameters of `install-wsl.ps1`:
- `-Distro <string>`: Target WSL2 distro (defaults to the default distro in `wsl -l -v`).
- `-Version <string>`: Release tag (e.g. `v0.5.0`) or `latest` (default).
- `-SkipDoctor`: Skip the trailing `workbee doctor --offline` check.
- `-NonInteractive`: Fail fast with actionable non-zero exit messages instead of interactive terminal guidance.

What `install-wsl.ps1` enforces:
- Blocks **WSL1** distros and prints `wsl --set-version <distro> 2`.
- Checks for `curl` and `git` inside the distro without ever calling `sudo`.
- Installs via `workbee-installer.sh` inside WSL2, verifies `workbee --version` and `workbee doctor --offline`, and prints the exact `wsl -d <distro> -- /abs/path/to/workbee connect --wsl <distro>` command for Step 4.
- Keep repositories and `data_dir` inside the WSL native filesystem (`~/`), not under `/mnt/<drive>/`, to avoid slow 9P I/O.

After installation inside WSL2, execute Steps 2–5 **inside that WSL2 distro** (for example via `wsl -d <distro> -- ...`) except for pasting the final bridge JSON into your Windows-side main agent.

---

## Step 2 — Configure LLM Access (Magpie First, Local/Cloud Fallbacks)

Check existing WorkBee config first:

```sh
workbee config path
workbee config validate 2>/dev/null || echo "not configured yet"
```

If `config.toml` already exists and validates, **do not overwrite it** unless the user asked to reconfigure it. Otherwise, follow this strict priority order:

### Priority 1 — Magpie Gateway (`127.0.0.1:3425`, Recommended)

Check whether Magpie is installed or serving locally:

```sh
command -v magpie && magpie status || true
curl -fsS --max-time 1 "${WORKBEE_MAGPIE_URL:-http://127.0.0.1:3425/v1}/models" >/dev/null && echo "magpie gateway reachable" || echo "magpie gateway unreachable"
```

#### Option 1A — Magpie Agent Plugin (Recommended)

When `magpie` CLI is available, install the `magpie-agent-workbee` plugin so the user can switch models or route groups (`group/*`) from Magpie with lossless TOML patching and one-click restore:

```sh
# From npm:
magpie plugin add npm:magpie-agent-workbee

# Or from a local WorkBee repository checkout:
magpie plugin add ./integrations/magpie-agent-workbee
```

If no `~/.config/workbee/config.toml` exists yet, initialize the base config and data directory first so non-LLM defaults (`[limits]`, unified `[presets].allow`, `[storage]`, `data_dir`) are in place:

```sh
workbee init -y --json
```

Then ask the user which model or route group from Magpie they want WorkBee to use (or let them pick in Magpie's Agents page), and activate it:

```sh
magpie workbee <model-or-route-group>   # e.g. magpie workbee group/default
```

Magpie writes `llm.base_url`, `llm.protocol` (`openai_chat`), `llm.model`, and `llm.api_key` directly into `~/.config/workbee/config.toml` (which WorkBee masks in `config show`, `doctor`, and logs; keep `config.toml` `0600`) and syncs Library resources to `~/.config/workbee/managed/` (`AGENTS.md`, `skills/`, and `mcp.json`, where managed MCP servers default to `read_only` / `verification` access only until writable `mutating` tools are granted via `[mcp.policy.<name>]`). Run `workbee broker restart` after syncing when no bees are active so a running broker reloads the config.

Disconnecting at any time (`magpie workbee disconnect`) restores `config.toml` byte-for-byte. If upgrading from `0.3.x`, always run `magpie workbee disconnect` **before** upgrading so the `0.3.x` bridge removes `~/.config/workbee/magpie.key` and restores `[llm]`.

> **Windows + WSL2 note for Magpie**: If Magpie runs on Windows while WorkBee runs inside WSL2 without mirrored networking, `127.0.0.1:3425` inside WSL2 will not reach the Windows host. Enable **"Share on local network"** in Magpie or set `networkingMode=mirrored` in `%USERPROFILE%\.wslconfig`.

#### Option 1B — Direct Magpie Gateway Config (Without Plugin)

If the Magpie gateway is reachable and you want `workbee init` to write `[llm]` directly, probe `GET ${WORKBEE_MAGPIE_URL:-http://127.0.0.1:3425/v1}/models` or let `workbee init` inspect it, verify which key variable or `0600` key file holds the gateway key, and run:

```sh
workbee init -y \
  --preset cloud \
  --llm-base-url "${WORKBEE_MAGPIE_URL:-http://127.0.0.1:3425/v1}" \
  --llm-model "<chosen-model-or-group>" \
  --llm-api-key-env "<ENV_VAR_NAME>" \
  --json
```

### Priority 2 — Local Ollama or LM Studio

If Magpie is not available, check whether Ollama (`127.0.0.1:11434`) or LM Studio (`127.0.0.1:1234`) is running:

```sh
workbee init -y --preset local --json
```

`workbee init --preset local` probes Magpie (`127.0.0.1:3425`), Ollama (`127.0.0.1:11434`), and LM Studio (`127.0.0.1:1234`) in order, picks the first reachable endpoint and model, writes the unified `[llm]` and `[presets].allow` configuration, runs an `execute_code` smoke test, and prints a JSON summary (`ok`, `config_path`, `data_dir`, `llm`, `smoke_test`, `detected_endpoints`).

> **Note**: WorkBee now uses a single general-purpose worker model (`[llm]`) and unified `[presets].allow`. Legacy `--preset per-role` (`--llm-scout-model`, `--llm-editor-model`, `--llm-verifier-model`) and `[llm.profiles.*]` remain accepted for backwards compatibility with deprecation warnings, but new installs should configure a single `[llm]` endpoint so every worker shares one KV-cache prefix.

### Priority 3 — Existing Cloud Environment Variable or Key File

If neither Magpie nor a local runner is active, check which standard API key variables exist **by name only** (never print values):

```sh
for v in WORKBEE_LLM_API_KEY OPENAI_API_KEY ANTHROPIC_API_KEY GEMINI_API_KEY OPENROUTER_API_KEY DEEPSEEK_API_KEY; do
  eval "test -n \"\${$v:-}\"" && echo "SET:$v"
done
```

If an appropriate endpoint URL, model, wire protocol, and key source (`--llm-api-key-env` or `0600` `--llm-api-key-file`) are known from the user or environment, run:

```sh
workbee init -y \
  --preset cloud \
  --llm-base-url "<ENDPOINT_URL>" \
  --llm-model "<MODEL_ID>" \
  --llm-protocol "<openai_chat|openai_responses|anthropic_messages|google_gemini>" \
  --llm-api-key-env "<ENV_VAR_NAME>" \
  --json
```

If using a `0600` key file instead of an environment variable, replace `--llm-api-key-env <VAR>` with `--llm-api-key-file <PATH>`.

If **no** Magpie, local endpoint, or API key source is found: **stop and ask the user** for the OpenAI/Anthropic/Gemini-compatible base URL, model ID, wire protocol, and either the environment variable name or `0600` file path holding the key.

Notes on `workbee init` flags:
- `--data-dir <PATH>`: Override `~/.workbee` (on macOS, `/Volumes/...` paths fail closed if unmounted).
- `--skip-smoke-test`: Write `config.toml` even if the pre-write `execute_code` smoke test fails (use only when debugging an endpoint or deferring validation with user consent).
- `--force`: Replace an existing `config.toml` (only with explicit user approval).

---

## Step 3 — Verify Host & Diagnostics (`workbee doctor`)

Run the machine-readable diagnostic report:

```sh
workbee doctor --json
```

Check the JSON output:
- `"level"` must be `"ok"` or `"warn"` (exit code `0`). If `"level"` is `"fail"` (exit code non-zero), inspect the failing item(s) in `"checks"` (`name`, `level`, `detail`) and fix before proceeding.
- **Sandbox check**: macOS requires Seatbelt (`sandbox-exec`); Linux requires Landlock/namespaces (WSL1 fails here).
- **Tools check**: `git` (`>= 2.38` recommended for `merge-tree` conflict dry runs) and `rg` (`ripgrep`) must be present.
- **Magpie check**: If `[llm].base_url` points at Magpie (`127.0.0.1:3425` / `WORKBEE_MAGPIE_URL`) and the gateway is unreachable, `doctor` emits a failing `"magpie"` check advising you to start Magpie and run `magpie status` (under `--offline`, it warns instead of failing); `"managed"` also summarizes `~/.config/workbee/managed/` and any normalized MCP server renames or warnings.
- **Deprecation check**: If an existing `config.toml` still uses legacy `[presets].scout|verifier|editor`, `[acp].default_profile|max_profile`, `[limits].scout_max_steps`, or `[llm.profiles.*]`, `doctor` reports warnings recommending the unified `[presets].allow`, `[acp].default_read_only` / `require_read_only`, and `[llm]` keys.
- **Config & Broker**: Run `workbee config validate`, and if a broker is already running from before `init`, restart it:

```sh
workbee config validate
workbee broker status --json
# If running with an older config fingerprint:
workbee broker restart
```

---

## Step 4 — Connect to the Main Agent (`workbee connect`)

### Native macOS or Linux Host

First run a read-only preview:

```sh
workbee connect
```

This detects **Claude Code** (`~/.claude.json`), **Codex CLI** (`~/.codex/config.toml`), and **Cursor** (`~/.cursor/mcp.json`), and prints manual setup entries for **Gemini CLI**, **OpenCode**, **Pi**, and **VS Code**.

**Ask the user before modifying their main-agent configuration.** Once approved:

```sh
workbee connect --write --install-skill
```

- `--write` backs up each existing file (`.bak`) and inserts only the `workbee` MCP entry (`workbee mcp`), leaving other settings untouched.
- `--install-skill` installs the `workbee-swarm` dispatch guide skill into detected agent skill directories.
- To undo later: `workbee connect --remove`.

For **ACP v1 clients** (such as **T3 Code** or **Zed**), register `workbee` with no subcommand (`"command": "workbee", "args": []` for fail-closed read-only by default, or `["--default-read-only=false"]` for writable sessions by default, or `["--require-read-only"]` to lock read-only); see [Integration Guide](integration.md) for static and dynamic `readOnly` setups.

### Windows Main Agent Bridging to WSL2

When the main agent (Claude Code, Cursor, Codex, T3 Code) runs on **Windows** and WorkBee runs inside **WSL2**, run inside the WSL2 distro:

```sh
workbee connect --wsl
# Or pin a specific distro:
workbee connect --wsl Ubuntu-24.04
```

`workbee connect --wsl` is **strictly print-only** (it never writes files across the WSL boundary) and outputs both MCP and ACP JSON blocks pointing `wsl.exe` at the **absolute POSIX path** of `workbee` inside WSL2:

```json
{
  "mcpServers": {
    "workbee": {
      "command": "wsl.exe",
      "args": ["-d", "Ubuntu-24.04", "--", "/home/<user>/.cargo/bin/workbee", "mcp"]
    }
  },
  "agents": {
    "workbee": {
      "command": "wsl.exe",
      "args": ["-d", "Ubuntu-24.04", "--", "/home/<user>/.cargo/bin/workbee"]
    }
  }
}
```

> Never wrap `workbee` or `workbee mcp` inside `bash -lc` in MCP/ACP configs: login shell startup scripts (`.bashrc`/`.profile`) printing text will corrupt stdio JSON-RPC framing.

Show the generated JSON to the user and ask before pasting/writing it into their Windows-side agent config.

---

## Step 5 — End-to-End Smoke Test & Report

Run a `readOnly` worker against the current directory (or a small git repository) to verify broker startup, OS sandboxing, QuickJS Code Mode, and LLM tool calling end-to-end:

```sh
workbee run --read-only --json "Summarize this repository in 3 bullets"
```

Confirm:
- Exit code is `0` and the JSON response includes a completed summary without `runner_unavailable` or sandbox failures.
- You can inspect active/recent runs with `workbee ps --all --json` or `workbee status --text`.

Finally, give the user a concise summary:
- Installed `workbee` version and binary path (and WSL distro if on Windows)
- `config.toml` path and `data_dir` path
- Active LLM source (Magpie plugin / direct Magpie / Ollama / LM Studio / env var name) and configured model
- `workbee doctor --json` overall level
- Connected main agent(s) (or printed WSL bridge JSON) and whether a restart of the main agent is needed
- Result of the `workbee run --read-only` smoke test
