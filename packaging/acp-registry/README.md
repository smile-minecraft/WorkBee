# ACP Registry submission template

`workbee/agent.json` and `workbee/icon.svg` are the template for submitting WorkBee to the
[ACP Registry](https://github.com/agentclientprotocol/registry). They are **not** submitted
as-is: complete the release-time steps below first, then copy the `workbee/` directory into a
fork of the registry repo (as `workbee/agent.json` + `workbee/icon.svg`) and open the PR.

## Release-time checklist

1. **Version** — set `version` and every `archive` URL tag (`/download/v<version>/…`) to the
   release being registered. The registry rejects `/latest/` URLs and any URL whose version
   differs from `version`.
2. **`sha256`** — fill in each target's `sha256` (64 hex chars) from the published
   `workbee-<target>.tar.gz.sha256` release assets, or from the release's `sha256.sum`
   checksum list via `scripts/sync-acp-registry.sh` (see "Syncing `agent.json` after a
   release" below). The schema rejects placeholder values, so the template omits the field
   (it is optional); do not submit a release without adding the real digests —
   `verify_agents.py` recomputes the digest of the downloaded archive and fails on mismatch.
3. **Archives** — Unix artifacts are `.tar.gz` (`dist-workspace.toml` sets
   `unix-archive = ".tar.gz"`); each archive contains one `workbee-<target>/` directory, which
   is why every `cmd` is `./workbee-<target>/workbee`. No Windows target is published.
4. **License** — WorkBee is dual-licensed `MIT OR Apache-2.0` (`LICENSE-MIT` /
   `LICENSE-APACHE` in the repo root); `license_url` points at `LICENSE-MIT`.

## Syncing `agent.json` after a release

`scripts/sync-acp-registry.sh` (a thin wrapper around
`scripts/sync_acp_registry.py`, Python 3 standard library only) updates
`workbee/agent.json` deterministically from a release version and a
`sha256sum`-format checksum list (`<hex>  <archive filename>` per line, as in the
release's `sha256.sum` asset). It sets `version`, rewrites all six Unix platforms'
`archive` URLs and `sha256` values, and recomputes each `cmd` from its target
triple; every other field and the existing key order are preserved, with two-space
indentation and a trailing newline. If any platform is missing, any digest is not
64 hex characters, or the result is not valid JSON, the script exits non-zero
without modifying the file.

```sh
# 1. Download the release's checksum list (adjust the tag as needed).
curl -fsSL -o sha256.sum \
  https://github.com/smile-minecraft/WorkBee/releases/download/v0.5.0/sha256.sum

# 2. Sync agent.json in place (--version also accepts a leading "v").
scripts/sync-acp-registry.sh --version 0.5.0 --sums sha256.sum
# Or call the Python entry point directly:
# python3 scripts/sync_acp_registry.py --version 0.5.0 --sums sha256.sum

# 3. Validate the committed file without writing (--sums/--version optional;
#    when given, the file must already match them).
scripts/sync-acp-registry.sh --check
scripts/sync-acp-registry.sh --check --version 0.5.0 --sums sha256.sum
```

After syncing, run `--check`, review the diff, commit `workbee/agent.json` with the
release change, then copy `workbee/` into the registry fork and open the submission PR
as described above. The script never downloads anything itself; fetching `sha256.sum`
is a manual step (step 1), so the sync stays reproducible offline.

## What the registry CI checks (`verify_agents.py --auth-check`)

On `ubuntu-latest`, per agent, the registry downloads the archive for the runner's platform
(`linux-x86_64` for glibc), extracts it, and spawns the binary in an isolated sandbox: empty
temporary `HOME`, minimal environment (path-like variables only, `TERM=dumb`), and `cwd` set
to the extraction directory (not a git repository). It sends a single `initialize` request
(protocol version 1, legacy `terminal` capability plus `_meta` terminal-auth markers) and
requires a non-empty `authMethods` list containing a `terminal` or `agent` method. It does
**not** send `authenticate` or `session/new`.

WorkBee meets that handshake without any configuration:

- `initialize` always advertises one terminal auth method
  (`{ type: "terminal", id: "llm-endpoint", args: ["init"] }`) and answers before any broker
  or data-directory access happens.
- With no LLM endpoint configured, `session/new` and `authenticate` return ACP
  `AUTH_REQUIRED` (`-32000`) naming `workbee init`; the client runs `workbee init` in a
  terminal (the terminal-auth flow) to configure `[llm]` in `~/.config/workbee/config.toml`.
- `icon.svg` is 16×16 monochrome (`currentColor` only), as the registry build requires.
