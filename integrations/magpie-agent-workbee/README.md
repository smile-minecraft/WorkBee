# magpie-agent-workbee

Zero-dependency Magpie Agent plugin for [WorkBee](https://github.com/smile-minecraft/WorkBee).
Pick a model or route group for WorkBee on the Magpie Agent page; disconnecting restores the
original WorkBee configuration losslessly.

## How it works

Two layers, following the Magpie TOML Agent plugin pattern:

- `workbee.agent.js` runs in the Magpie moejs sandbox. It declares the agent
  (id `workbee`, bin `workbee`, dir `~/.config/workbee`) and exports `connect({ gateway, model, models })`,
  which maps the gateway selection into the JSON document Magpie writes to
  `~/.config/magpie-workbee/selection.json`.
- `index.mjs` is the Bun plugin-host entry. It watches `selection.json` and drives the bridge:
  - `bridge.mjs` resolves the WorkBee config (`$WORKBEE_CONFIG` or `~/.config/workbee/config.toml`,
    with Windows-to-WSL2 bridging via `wsl.exe`), validates the selection, writes the gateway key
    to a separate `0600` file (`~/.config/workbee/magpie.key` — never into `config.toml` or the state file),
    losslessly patches only `[llm]` (and optional `[llm.profiles.scout]` / `[llm.profiles.verifier]`
    `model` when present in the catalog), runs `workbee config validate` (rolling back on failure),
    and restarts an idle broker — never with `--force` while bees are running.
  - `toml-patch.mjs` is the dependency-free, comment-preserving TOML section patcher.
  - Restore reverts only the managed sections. Edits you make afterwards to other sections
    (e.g. `[presets]`) are kept. If `config.toml` did not exist before, it is removed again, and
    `magpie.key` is deleted. Apply and Restore are idempotent.

The bridge records the pre-takeover managed sections and a hash in
`~/.config/magpie-workbee/state.json` (`0600`, no key material). Optional per-role models come from
`~/.config/magpie-workbee/profiles.json` (`{ "scout": "...", "verifier": "..." }`) or plugin options;
each must be present in the selection `catalogIds`.

## Requirements

- WorkBee installed (`workbee` on `PATH`) for post-write validation and broker restart.
- Node 18+ or Bun to run the bridge and tests. No runtime dependencies.

## Usage

Install via Magpie (from this repository checkout):

```bash
magpie plugin add ./integrations/magpie-agent-workbee
```

Then select a model for WorkBee on the Magpie Agent page. Disconnecting the agent restores the
original `[llm]` section. After syncing, an idle broker is restarted automatically; if bees are
running, finish them first and run `workbee broker restart` manually.

### WSL2 (Windows)

When no native `~/.config/workbee/config.toml` exists on Windows, the bridge probes the default
WSL distro (override with `MAGPIE_WORKBEE_WSL_DISTRO`) for `$HOME/.config/workbee/config.toml`.
If the Magpie gateway binds to `127.0.0.1` and WSL is not in mirrored networking mode, enable
Magpie "Share on local network" or switch WSL to mirrored networking mode
(`.wslconfig`: `networkingMode=mirrored`).

## Safety

- The gateway key is written only to `magpie.key` (`0600`, atomic rename) — never to
  `config.toml`, `state.json`, or logs.
- `[limits]`, `[presets]`, `[permissions]`, `[acp]`, `[mcp.servers]`, `[storage]` and all comments
  outside the managed sections are never modified.
- Malformed selections (non-http(s) URL, embedded credentials, query string, control characters
  in the model id, non-printable key) are rejected before anything is written.

## Tests

```bash
node --test workbee.test.mjs   # or: bun test
```

## License

MIT
