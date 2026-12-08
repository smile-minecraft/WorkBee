// workbee.test.mjs - Magpie WorkBee plugin tests (node --test / bun test compatible)
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, test } from "node:test";

import {
  applySelection,
  restoreSelection,
  validateBaseUrl,
  validateModelId,
  validateApiKey,
  resolveWorkbeeConfigPath,
  detectWslConfigPath,
  buildWslNetworkWarning,
  checkWslMirrored,
  isSelectionDisconnected,
} from "./bridge.mjs";
import { getSectionText, getSectionValue, setKeyInSection } from "./toml-patch.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const SECRET_KEY = "sk-magpie-SECRET-do-not-leak-123456";

function tmpHome(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "magpie-workbee-test-"));
  if (t && typeof t.after === "function") {
    t.after(() => { try { fs.rmSync(dir, { recursive: true, force: true }); } catch {} });
  }
  return dir;
}

function configPathOf(home) {
  return path.join(home, ".config", "workbee", "config.toml");
}
function keyPathOf(home) {
  return path.join(home, ".config", "workbee", "magpie.key");
}
function statePathOf(home) {
  return path.join(home, ".config", "magpie-workbee", "state.json");
}
function profilesPathOf(home) {
  return path.join(home, ".config", "magpie-workbee", "profiles.json");
}
function writeConfig(home, content) {
  const p = configPathOf(home);
  fs.mkdirSync(path.dirname(p), { recursive: true });
  fs.writeFileSync(p, content, "utf8");
  return p;
}
function readConfig(home) {
  return fs.readFileSync(configPathOf(home), "utf8");
}
function readState(home) {
  return JSON.parse(fs.readFileSync(statePathOf(home), "utf8"));
}

function fakeExecFactory(opts = {}) {
  const calls = [];
  const exec = async (cmd, args) => {
    calls.push({ cmd, args: [...args] });
    const joined = args.join(" ");
    if (opts.validateFails && joined.includes("config validate")) {
      return { code: 1, stdout: "", stderr: "fake: invalid config" };
    }
    if (joined.includes("config validate")) return { code: 0, stdout: "valid", stderr: "" };
    if (joined.includes("broker status")) {
      if (opts.brokerRunning) {
        return { code: 0, stdout: JSON.stringify({ pid: 4242, activeSessions: opts.activeSessions ?? 0 }), stderr: "" };
      }
      return { code: 0, stdout: JSON.stringify({ running: false }), stderr: "" };
    }
    if (joined.includes("ps --json") || (args[0] === "ps" && args.includes("--json"))) {
      return { code: 0, stdout: JSON.stringify(opts.psList ?? []), stderr: "" };
    }
    if (joined.includes("broker restart")) return { code: 0, stdout: "restarted", stderr: "" };
    // WSL probes
    if (cmd === "wsl.exe" && joined.includes("$HOME/.config/workbee/config.toml")) {
      return { code: 0, stdout: opts.wslHomePath ?? "/home/tester/.config/workbee/config.toml", stderr: "" };
    }
    if (cmd === "wsl.exe" && args.includes("test")) {
      return { code: opts.wslExists === false ? 1 : 0, stdout: "", stderr: "" };
    }
    if (cmd === "wsl.exe" && joined.includes("ip route")) {
      return { code: 0, stdout: opts.wslRoute ?? "default via 172.20.0.1 dev eth0", stderr: "" };
    }
    return { code: 0, stdout: "", stderr: "" };
  };
  return { exec, calls };
}

function baseSelection(extra = {}) {
  return {
    gateway: { baseURL: "http://127.0.0.1:8319/model", key: SECRET_KEY },
    model: "gpt-test-1",
    catalogIds: ["gpt-test-1", "scout-model", "verifier-model"],
    metadata: { context: 128000 },
    ...extra,
  };
}

function baseOptions(home, exec, extra = {}) {
  return {
    homeDir: home,
    env: {},
    platform: "linux",
    exec,
    workbeeBin: "workbee",
    log: () => {},
    ...extra,
  };
}

const RICH_CONFIG = [
  "# WorkBee user config - hands off comments",
  "",
  "[llm]",
  "# original endpoint comment",
  'base_url = "https://old.example/v1" # old endpoint',
  'model = "old-model"',
  'protocol = "openai_chat"',
  'api_key_env = "WORKBEE_LLM_API_KEY"',
  "",
  "[limits]",
  "max_context_tokens = 200000",
  "",
  "# presets must survive restore byte-for-byte",
  "[presets]",
  "default = \"editor\"",
  "",
  "[permissions]",
  "allow_publish_pr = true",
  "",
  "[storage]",
  'data_dir = "~/.workbee"',
  "",
].join("\n");

describe("static agent sandbox contract", () => {
  test("workbee.agent.js has no import/require/Node/Bun APIs and exports agent+connect", async () => {
    const src = fs.readFileSync(path.join(here, "workbee.agent.js"), "utf8");
    assert.equal(/\bimport\b/.test(src), false, "must not contain import");
    assert.equal(/\brequire\b/.test(src), false, "must not contain require");
    assert.equal(src.includes("process"), false, "must not contain process");
    assert.equal(src.includes("Bun"), false, "must not contain Bun");
    assert.equal(src.includes("node:"), false, "must not contain node:");
    // 動態載入驗證 connect 行為
    const mod = await import("./workbee.agent.js");
    assert.equal(mod.agent.id, "workbee");
    assert.equal(mod.agent.name, "WorkBee");
    assert.equal(mod.agent.bin, "workbee");
    assert.equal(mod.agent.dir, "~/.config/workbee");
    assert.equal(mod.agent.config, "~/.config/magpie-workbee/selection.json");
    assert.equal(mod.agent.format, "json");
    assert.equal(mod.agent.model, "model");
    assert.deepEqual(mod.agent.ua, ["workbee"]);
    assert.equal(mod.agent.wsl, true);
    assert.match(String(mod.agent.icon), /^data:image\/svg\+xml/);
    assert.ok(mod.agent.notice.en.includes("workbee broker restart"));
    assert.ok(mod.agent.notice.zh.includes("workbee broker restart"));
    const sel = mod.connect({
      gateway: { v1: "http://127.0.0.1:8319/model", key: "k1" },
      model: { id: "m-1", context: 64000 },
      models: [{ id: "m-1" }, { id: "m-2" }],
    });
    assert.equal(sel.gateway.baseURL, "http://127.0.0.1:8319/model");
    assert.equal(sel.gateway.key, "k1");
    assert.equal(sel.model, "m-1");
    assert.equal(sel.metadata.context, 64000);
    assert.deepEqual(sel.catalogIds, ["m-1", "m-2"]);
    const sel2 = mod.connect({ gateway: { v1: "http://h/v1", key: "k" }, model: { id: "x" }, models: [] });
    assert.equal(sel2.metadata.context, null);
    assert.throws(() => mod.connect({ gateway: { key: "k" }, model: { id: "x" }, models: [] }));
    assert.throws(() => mod.connect({ gateway: { v1: "http://h", key: "" }, model: { id: "x" }, models: [] }));
    assert.throws(() => mod.connect({ gateway: { v1: "http://h", key: "k" }, model: {}, models: [] }));
  });
});

describe("input validation", () => {
  test("rejects credential/query/newline/non-http URLs", () => {
    assert.throws(() => validateBaseUrl("http://user:pass@host/v1"));
    assert.throws(() => validateBaseUrl("https://host/v1?key=x"));
    assert.throws(() => validateBaseUrl("ftp://host/v1"));
    assert.throws(() => validateBaseUrl("http://host/v1\n[evil]"));
    assert.throws(() => validateBaseUrl(""));
    assert.equal(validateBaseUrl("http://127.0.0.1:8319/model/"), "http://127.0.0.1:8319/model");
  });

  test("rejects model injection characters", () => {
    for (const bad of ['a"b', "a\nb", "a[b", "a]b", "a#b", "a\\b", " lead", "trail ", "a\tb"]) {
      assert.throws(() => validateModelId(bad), undefined, JSON.stringify(bad));
    }
    assert.equal(validateModelId("gpt-4o-mini"), "gpt-4o-mini");
    assert.equal(validateModelId("openai/gpt-5:free"), "openai/gpt-5:free");
  });

  test("rejects whitespace/newline keys without echoing the key", () => {
    assert.throws(() => validateApiKey("has space"));
    assert.throws(() => validateApiKey("line1\nline2"));
    assert.throws(() => validateApiKey(""));
    assert.throws(() => validateApiKey("tab\there"));
    try {
      validateApiKey("bad key with space");
      assert.unreachable();
    } catch (err) {
      assert.equal(String(err.message).includes("bad key"), false);
    }
    assert.equal(validateApiKey("sk-abc_123+/=XYZ"), "sk-abc_123+/=XYZ");
  });

  test("WORKBEE_CONFIG relative path is rejected", () => {
    assert.throws(() => resolveWorkbeeConfigPath({ env: { WORKBEE_CONFIG: "relative/config.toml" }, homeDir: "/home/me" }));
    assert.equal(
      resolveWorkbeeConfigPath({ env: { WORKBEE_CONFIG: "~/custom.toml" }, homeDir: "/home/me" }),
      path.join("/home/me", "custom.toml"),
    );
    assert.equal(
      resolveWorkbeeConfigPath({ env: {}, homeDir: "/home/me" }),
      path.join("/home/me", ".config", "workbee", "config.toml"),
    );
  });
});

describe("toml patch primitives", () => {
  test("setKeyInSection preserves comments and other sections", () => {
    const next = setKeyInSection(RICH_CONFIG, "llm", "model", "new-model");
    assert.ok(next.includes("# original endpoint comment"));
    assert.ok(next.includes('base_url = "https://old.example/v1" # old endpoint'));
    assert.ok(next.includes('model = "new-model"'));
    assert.ok(next.includes("[presets]"));
    assert.equal(getSectionValue(next, "llm", "model"), '"new-model"');
    assert.ok(getSectionText(next, "llm").startsWith("[llm]"));
  });
});

describe("apply / restore", () => {
  test("empty/missing config: creates file, then restore removes it", async (t) => {
    const home = tmpHome(t);
    const { exec } = fakeExecFactory({});
    const res = await applySelection(baseSelection(), baseOptions(home, exec));
    assert.equal(res.applied, true);
    const written = readConfig(home);
    assert.ok(written.includes("[llm]"));
    assert.ok(written.includes('base_url = "http://127.0.0.1:8319/model"'));
    assert.ok(written.includes('model = "gpt-test-1"'));
    assert.ok(written.includes('protocol = "openai_chat"'));
    assert.ok(written.includes('api_key_file = "~/.config/workbee/magpie.key"'));
    assert.equal(written.includes(SECRET_KEY), false);
    assert.equal(fs.existsSync(keyPathOf(home)), true);
    assert.equal(fs.readFileSync(keyPathOf(home), "utf8").trim(), SECRET_KEY);
    const restored = await restoreSelection(baseOptions(home, exec));
    assert.equal(restored.restored, true);
    assert.equal(fs.existsSync(configPathOf(home)), false, "originally-missing config removed");
    assert.equal(fs.existsSync(keyPathOf(home)), false);
  });

  test("rich commented config: lossless patch, limits untouched, profiles written", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    // profiles.json 來源
    fs.mkdirSync(path.dirname(profilesPathOf(home)), { recursive: true });
    fs.writeFileSync(profilesPathOf(home), JSON.stringify({ scout: "scout-model", verifier: "verifier-model" }), "utf8");
    const { exec, calls } = fakeExecFactory({ brokerRunning: true, activeSessions: 0, psList: [] });
    await applySelection(baseSelection(), baseOptions(home, exec));
    const written = readConfig(home);
    // 註解與其他區段保留
    assert.ok(written.includes("# WorkBee user config - hands off comments"));
    assert.ok(written.includes("# original endpoint comment"));
    assert.ok(written.includes("# presets must survive restore byte-for-byte"));
    assert.ok(written.includes("max_context_tokens = 200000"), "[limits] untouched");
    assert.ok(written.includes('default = "editor"'), "[presets] untouched");
    assert.ok(written.includes("allow_publish_pr = true"), "[permissions] untouched");
    assert.ok(written.includes('data_dir = "~/.workbee"'), "[storage] untouched");
    // 受管鍵更新
    assert.ok(written.includes('base_url = "http://127.0.0.1:8319/model" # old endpoint'));
    assert.ok(written.includes('model = "gpt-test-1"'));
    assert.ok(written.includes('api_key_file = "~/.config/workbee/magpie.key"'));
    assert.equal(written.includes('api_key_env = "WORKBEE_LLM_API_KEY"'), false, "api_key_env removed from [llm]");
    // profiles
    assert.ok(written.includes("[llm.profiles.scout]"));
    assert.ok(written.includes('model = "scout-model"'));
    assert.ok(written.includes("[llm.profiles.verifier]"));
    assert.ok(written.includes('model = "verifier-model"'));
    // 金鑰不在 config/state
    assert.equal(written.includes(SECRET_KEY), false);
    const stateRaw = fs.readFileSync(statePathOf(home), "utf8");
    assert.equal(stateRaw.includes(SECRET_KEY), false);
    const state = JSON.parse(stateRaw);
    assert.equal(state.replaced.apiKeyEnv, "WORKBEE_LLM_API_KEY");
    assert.ok(state.originalHash);
    assert.ok(state.sections.llm.includes("old-model"));
    // broker 閒置應 restart 且絕不 --force
    const restartCall = calls.find((c) => c.args.join(" ").includes("broker restart"));
    assert.ok(restartCall, "idle broker restarted");
    assert.equal(restartCall.args.includes("--force"), false);
  });

  test("profile model outside catalogIds is skipped with warning", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const logs = [];
    const { exec } = fakeExecFactory({});
    await applySelection(
      baseSelection(),
      baseOptions(home, exec, { scout: "not-in-catalog", log: (l, m) => logs.push(l + ": " + m) }),
    );
    const written = readConfig(home);
    assert.equal(written.includes("[llm.profiles.scout]"), false);
    assert.ok(logs.some((l) => l.includes("not in catalogIds")));
  });

  test("user edits [presets] after takeover survive restore; [llm] reverts", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    // 接管後使用者改 [presets]
    const afterApply = readConfig(home);
    const userEdited = afterApply.replace('default = "editor"', 'default = "scout"  # user changed after takeover');
    fs.writeFileSync(configPathOf(home), userEdited, "utf8");
    await restoreSelection(baseOptions(home, exec));
    const restored = readConfig(home);
    assert.ok(restored.includes('default = "scout"  # user changed after takeover'), "[presets] edit kept");
    assert.ok(restored.includes('model = "old-model"'), "[llm] reverted");
    assert.ok(restored.includes('base_url = "https://old.example/v1"'), "[llm] base_url reverted");
    assert.ok(restored.includes('api_key_env = "WORKBEE_LLM_API_KEY"'), "api_key_env restored");
    assert.equal(restored.includes("api_key_file"), false);
    assert.equal(fs.existsSync(keyPathOf(home)), false);
    assert.equal(fs.existsSync(statePathOf(home)), false, "state consumed by restore");
  });

  test("apply/restore idempotency", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    const once = readConfig(home);
    await applySelection(baseSelection(), baseOptions(home, exec));
    assert.equal(readConfig(home), once, "second apply is a no-op rewrite");
    const r1 = await restoreSelection(baseOptions(home, exec));
    assert.equal(r1.restored, true);
    const afterFirst = readConfig(home);
    const r2 = await restoreSelection(baseOptions(home, exec));
    assert.equal(r2.restored, false);
    assert.equal(readConfig(home), afterFirst, "second restore changes nothing");
    // 迴圈再套用仍安全
    await applySelection(baseSelection(), baseOptions(home, exec));
    assert.ok(readConfig(home).includes('model = "gpt-test-1"'));
  });

  test("config validate failure rolls back", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const logs = [];
    const { exec } = fakeExecFactory({ validateFails: true });
    await assert.rejects(
      () => applySelection(baseSelection(), baseOptions(home, exec, { log: (l, m) => logs.push(l + ": " + m) })),
      /rolled back/,
    );
    assert.equal(readConfig(home), RICH_CONFIG, "config rolled back byte-for-byte");
    assert.equal(fs.existsSync(keyPathOf(home)), false, "key file removed on rollback");
    assert.ok(logs.some((l) => l.includes("config validate failed")));
  });

  test("running bees: broker is never restarted (and never --force)", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const { exec, calls } = fakeExecFactory({
      brokerRunning: true,
      activeSessions: 1,
      psList: [{ sessionId: "sess_x", state: "running" }],
    });
    await applySelection(baseSelection(), baseOptions(home, exec));
    assert.equal(
      calls.some((c) => c.args.join(" ").includes("broker restart")),
      false,
      "no restart while bees run",
    );
    assert.equal(calls.some((c) => c.args.includes("--force")), false);
  });

  test("magpie.key mode is 0600 and secret stays out of config/state", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    if (process.platform !== "win32") {
      const mode = fs.statSync(keyPathOf(home)).mode & 0o777;
      assert.equal(mode, 0o600, "magpie.key must be 0600, got " + mode.toString(8));
    }
    assert.equal(readConfig(home).includes(SECRET_KEY), false);
    assert.equal(fs.readFileSync(statePathOf(home), "utf8").includes(SECRET_KEY), false);
  });

  test("malicious selection values are rejected before writing", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const { exec } = fakeExecFactory({});
    await assert.rejects(() => applySelection(baseSelection({ model: 'evil"\n[llm]' }), baseOptions(home, exec)));
    await assert.rejects(() =>
      applySelection({ gateway: { baseURL: "http://u:p@h/v1", key: SECRET_KEY }, model: "m", catalogIds: [] }, baseOptions(home, exec)),
    );
    await assert.rejects(() =>
      applySelection({ gateway: { baseURL: "http://h/v1", key: "bad key" }, model: "m", catalogIds: [] }, baseOptions(home, exec)),
    );
    assert.equal(readConfig(home), RICH_CONFIG, "config untouched on rejection");
    assert.equal(fs.existsSync(keyPathOf(home)), false);
  });

  test("disconnected selection detection", () => {
    assert.equal(isSelectionDisconnected(null), true);
    assert.equal(isSelectionDisconnected({}), true);
    assert.equal(isSelectionDisconnected({ model: "m" }), true);
    assert.equal(isSelectionDisconnected(baseSelection()), false);
  });
});

describe("WSL bridging", () => {
  test("detectWslConfigPath probes win32 and respects distro override", async () => {
    const { exec, calls } = fakeExecFactory({});
    const found = await detectWslConfigPath({ platform: "win32", exec, env: { MAGPIE_WORKBEE_WSL_DISTRO: "Ubuntu-24.04" } });
    assert.equal(found.wslPath, "/home/tester/.config/workbee/config.toml");
    assert.equal(found.distro, "Ubuntu-24.04");
    assert.ok(calls.some((c) => c.cmd === "wsl.exe" && c.args.includes("-d") && c.args.includes("Ubuntu-24.04")));
    const { exec: exec2 } = fakeExecFactory({ wslExists: false });
    assert.equal(await detectWslConfigPath({ platform: "win32", exec: exec2, env: {} }), null);
    assert.equal(await detectWslConfigPath({ platform: "linux", exec, env: {} }), null);
  });

  test("loopback gateway warning only for loopback hosts", () => {
    const warn = buildWslNetworkWarning("http://127.0.0.1:8319/model");
    assert.ok(warn.includes("Share on local network"));
    assert.ok(warn.includes("mirrored"));
    assert.equal(buildWslNetworkWarning("https://gateway.example/v1"), null);
    assert.equal(buildWslNetworkWarning("http://192.168.1.5:8319/v1"), null);
  });

  test("checkWslMirrored reports unknown without explicit marker", async () => {
    const { exec } = fakeExecFactory({ wslRoute: "default via 172.20.0.1 dev eth0 proto dhcp" });
    assert.equal(await checkWslMirrored({ exec, env: {} }), "unknown");
    const { exec: exec2 } = fakeExecFactory({ wslRoute: "default via 10.0.0.1 dev eth0 mirrored" });
    assert.equal(await checkWslMirrored({ exec: exec2, env: {} }), "mirrored");
  });
});
