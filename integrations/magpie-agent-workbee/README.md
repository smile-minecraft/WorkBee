# magpie-agent-workbee

A descriptor-only [Magpie](https://usemagpie.ai) Agent plugin for [WorkBee](https://github.com/smile-minecraft/WorkBee). Pick a model or a `group/*` route on the Magpie Agents page; Magpie writes the choice straight into `~/.config/workbee/config.toml` as TOML dot paths and restores the previous bytes when you disconnect. There is no bridge process, no state file and no runtime dependency.

## What it does

`workbee.agent.js` declares the WorkBee agent to Magpie:

- `config: "~/.config/workbee/config.toml"`, `format: "toml"`, `model: "llm.model"` — Magpie edits the real WorkBee config in place.
- `connect({ gateway, model })` returns `llm.base_url`, `llm.protocol` (`openai_chat`) and `llm.api_key`, using the gateway's `v1` URL and `key`. It rejects missing fields, non-http(s) URLs, embedded credentials, query strings, control characters in the model id, and non-printable keys before Magpie writes anything.
- `library` points at `~/.config/workbee/managed/AGENTS.md` (instructions), `managed/mcp.json` (`mcpFormat: "claude"`) and `managed/skills/`. Tick the items you want in Magpie's Library; WorkBee reads them from that directory.
- `bin: "workbee"`, `dir: "~/.config/workbee"`, `wsl: true` and the `workbee` user-agent token are kept.

WorkBee adds `workbee/<version>` and `X-Magpie-Session` to requests itself. Per-role models (`[llm.profiles.scout]`, `[llm.profiles.editor]`, `[llm.profiles.verifier]`) are no longer managed by this plugin; set them in `config.toml` if you need them.

## Install

From npm:

```bash
magpie plugin add npm:magpie-agent-workbee
```

From a repository checkout:

```bash
magpie plugin add ./integrations/magpie-agent-workbee
```

Then choose a model or route group on the Magpie Agents page, or run:

```bash
magpie workbee group/default
magpie workbee disconnect
```

Disconnect is Magpie's own restore: it puts the managed keys back byte-for-byte, including comments and any later edits to other sections. `magpie uninstall` does the same. There is no separate restore command and nothing to clean up.

A running broker keeps the model it started with. After syncing, run `workbee broker restart` once no bees are running so the new model takes effect; the plugin never restarts the broker by itself.

### Upgrading from 0.3.x

0.3.x ran a Bun bridge that wrote the gateway key to `~/.config/workbee/magpie.key` and pointed `[llm] api_key_file` at it. 0.4.0 writes `[llm] api_key` directly. Do this in order:

1. With 0.3.x still installed, disconnect the agent (`magpie workbee disconnect` or Disconnect on the Agents page). The bridge restores `[llm]` and deletes `magpie.key`.
2. Confirm `~/.config/workbee/magpie.key` is gone and `workbee config validate` passes.
3. Install 0.4.0 with `magpie plugin add ...`, then select the model again.

If you already upgraded without step 1, clean up by hand before connecting again:

1. Disconnect WorkBee in Magpie if it is connected.
2. In `~/.config/workbee/config.toml`, restore `[llm]` (and any `[llm.profiles.*]` tables) to what you had before Magpie. The 0.3.x bridge kept that snapshot in `~/.config/magpie-workbee/state.json`. Remove the `api_key_file` line that points at `magpie.key`.
3. Delete `~/.config/workbee/magpie.key`.
4. Run `workbee config validate`, then delete `~/.config/magpie-workbee/`, which 0.4.0 no longer uses.
5. Select the model again in Magpie.

Otherwise the stale `api_key_file` stays next to the new `api_key` and WorkBee warns about two key sources.

## Library, MCP and skills

The descriptor tells Magpie where WorkBee expects its managed files:

| Library item | Path | Effect |
| --- | --- | --- |
| Instructions | `~/.config/workbee/managed/AGENTS.md` | Shared instructions, written between Magpie's marker lines and appended to WorkBee's system prompt |
| MCP | `~/.config/workbee/managed/mcp.json` | `claude` format; stdio servers are imported on config load |
| Skills | `~/.config/workbee/managed/skills/` | Skill directories linked into WorkBee's skill list |

MCP servers imported this way serve `scout` and `verifier` by default. To let `editor` use one, add a matching policy in `~/.config/workbee/config.toml`:

```toml
[mcp.policy.github]
editor_allow_all = true
```

Replace `github` with the server name from `managed/mcp.json`. For a narrower grant, use `editor_allow = ["tool_name"]` instead. A local `[mcp.servers.<server-name>]` always wins over a managed server of the same name. Review Library instructions, skills and servers before enabling them; they become part of an agent's context and tool set.

## Security notes

- WorkBee supports `[llm] api_key` as plaintext, and this plugin has to use it because Magpie writes values into TOML. WorkBee masks the key in `config validate`, `doctor` and other output, but anyone who can read `config.toml` can read the key. Keep that file private (mode `0600`) and never commit it.
- The key is validated as printable, non-empty characters and is never placed in a model id, URL, log line or error message.
- URLs must be http(s) without credentials or a query string; model ids must not contain TOML- or control-character syntax. Invalid input is rejected before the write.
- MCP policy stays explicit: enabling a server in Magpie's Library does not give `editor` its tools.

## Tests

```bash
npm test                  # node --test workbee.test.mjs
npm pack --dry-run        # descriptor, README, icon and license files only
```

## License

Licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

at your option.
