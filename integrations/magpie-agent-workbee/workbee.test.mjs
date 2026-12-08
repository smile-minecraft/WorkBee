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
  validateWslPath,
  validateWslDistro,
  hasPendingState,
  isSelectionDisconnected,
} from "./bridge.mjs";
import { getSectionText, getSectionValue, setKeyInSection, assertSupportedManagedForms, replaceSectionText } from "./toml-patch.mjs";
import { watchSelection } from "./index.mjs";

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
    if (joined.includes("wslinfo")) {
      return opts.wslNetworkingMode === undefined
        ? { code: 1, stdout: "", stderr: "no wslinfo" }
        : { code: 0, stdout: opts.wslNetworkingMode + "\n", stderr: "" };
    }
    if (cmd === "wsl.exe" && joined.includes("ip route")) {
      return { code: 0, stdout: opts.wslRoute ?? "default via 172.20.0.1 dev eth0", stderr: "" };
    }
    return { code: 0, stdout: "", stderr: "" };
  };
  return { exec, calls };
}

// 模擬 WSL 內檔案系統的 wsl.exe：以 Map 存放 Linux 路徑內容，
// 解析 bridge 的 sh -c 原子寫入腳本（tmp + chmod + mv），內容只經 stdin。
function fakeWslExecFactory(opts = {}) {
  const files = new Map(Object.entries(opts.files ?? {}));
  const modes = new Map();
  const calls = [];
  const exec = async (cmd, args, execOpts = {}) => {
    calls.push({ cmd, args: [...args], input: execOpts.input });
    const joined = args.join(" ");
    if (cmd === "wsl.exe" && joined.includes("$HOME/.config/workbee/config.toml")) {
      return { code: 0, stdout: opts.wslHomePath ?? "/home/tester/.config/workbee/config.toml", stderr: "" };
    }
    if (joined.includes("wslinfo")) {
      return opts.wslNetworkingMode === undefined
        ? { code: 1, stdout: "", stderr: "no wslinfo" }
        : { code: 0, stdout: opts.wslNetworkingMode + "\n", stderr: "" };
    }
    if (cmd === "wsl.exe" && args.includes("-e")) {
      const p = args[args.length - 1];
      return { code: files.has(p) ? 0 : 1, stdout: "", stderr: "" };
    }
    const sep = args.indexOf("--");
    if (cmd === "wsl.exe" && sep >= 0) {
      const rest = args.slice(sep + 1);
      if (rest[0] === "test" && rest[1] === "-f") return { code: files.has(rest[2]) ? 0 : 1, stdout: "", stderr: "" };
      if (rest[0] === "cat") {
        const p = rest[1];
        return files.has(p)
          ? { code: 0, stdout: files.get(p), stderr: "" }
          : { code: 1, stdout: "", stderr: "cat: " + p + ": No such file or directory" };
      }
      if (rest[0] === "rm") {
        const p = rest[rest.length - 1];
        files.delete(p);
        modes.delete(p);
        return { code: 0, stdout: "", stderr: "" };
      }
      if (rest[0] === "sh" && rest[1] === "-c") {
        const script = rest[2];
        const target = /mv "\$tmp" '([^']+)'/.exec(script)?.[1];
        const mode = /chmod (\d+)/.exec(script)?.[1];
        if (!target) return { code: 1, stdout: "", stderr: "fake wsl: cannot parse mv target" };
        files.set(target, String(execOpts.input ?? ""));
        if (mode) modes.set(target, mode);
        return { code: 0, stdout: "", stderr: "" };
      }
      if (rest[0] === "workbee") {
        if (joined.includes("config validate")) {
          return opts.validateFails ? { code: 1, stdout: "", stderr: "invalid" } : { code: 0, stdout: "valid", stderr: "" };
        }
        if (joined.includes("broker status")) return { code: 0, stdout: JSON.stringify({ running: false }), stderr: "" };
        if (joined.includes("broker restart")) return { code: 0, stdout: "restarted", stderr: "" };
      }
    }
    return { code: 0, stdout: "", stderr: "" };
  };
  return { exec, calls, files, modes };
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
    // magpie's agent descriptor takes `notice` as a plain string.
    assert.equal(typeof mod.agent.notice, "string");
    assert.ok(mod.agent.notice.includes("workbee broker restart"));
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

  test("multiline basic string containing a fake [llm] header is not patched", () => {
    const content = [
      "[rules]",
      'prompt = """',
      "[llm]",
      'model = "inside-string"',
      'say \\"hi\\" then [llm] again',
      '"""',
      "[llm]",
      'model = "real-old"',
      "",
    ].join("\n");
    const next = setKeyInSection(content, "llm", "model", "new-model");
    assert.ok(next.includes('model = "inside-string"'), "fake header inside string untouched");
    assert.ok(next.includes('model = "new-model"'), "real [llm] patched");
    assert.equal(getSectionValue(next, "rules", "prompt").includes("[llm]"), true);
    assert.equal(getSectionValue(next, "llm", "model"), '"new-model"');
  });

  test("multiline literal string containing a fake header is not patched", () => {
    const content = "[rules]\nprompt = '''\n[llm]\nmodel = \"inside\"\n'''\n[llm]\nmodel = \"real-old\"\n";
    const next = setKeyInSection(content, "llm", "model", "new-model");
    assert.ok(next.includes('model = "inside"'));
    assert.ok(next.includes('model = "new-model"'));
  });

  test("multiline array value: get, remove whole span, and replace leave no orphans", () => {
    const content = [
      "[llm]",
      'model = "old"',
      "api_key_command = [",
      '  "pass", # inline comment with ] bracket',
      '  "show ] # not comment",',
      "] # trailing comment",
      'api_key_env = "KEEP_AFTER"',
      "[other]",
      "x = 1",
      "",
    ].join("\n");
    const raw = getSectionValue(content, "llm", "api_key_command");
    assert.ok(raw.startsWith("["));
    assert.ok(raw.includes('"show ] # not comment"'));
    const removed = setKeyInSection(content, "llm", "api_key_command", null);
    assert.equal(removed.includes("pass"), false, "no orphan array lines");
    assert.equal(removed.includes("api_key_command"), false);
    assert.ok(removed.includes('api_key_env = "KEEP_AFTER"'), "following key preserved");
    const replaced = setKeyInSection(content, "llm", "api_key_command", "single");
    assert.ok(replaced.includes('api_key_command = "single" # trailing comment'));
    assert.equal(replaced.includes('"pass"'), false);
  });

  test("multiline string value removal deletes the whole span", () => {
    const content = '[llm]\napi_key_env = """\nPLACEHOLDER\n"""\nmodel = "old"\n';
    const next = setKeyInSection(content, "llm", "api_key_env", null);
    assert.equal(next.includes("PLACEHOLDER"), false);
    assert.ok(next.includes('model = "old"'));
  });

  test("quoted section headers are recognized without creating duplicates", () => {
    for (const header of ['["llm"]', '[ "llm" ]', "['llm']"]) {
      const content = header + '\nmodel = "old"\n';
      const next = setKeyInSection(content, "llm", "model", "new-model");
      assert.equal((next.match(/model = "new-model"/g) ?? []).length, 1, header);
      assert.ok(next.includes(header), "original quoted header preserved: " + header);
      assert.equal(next.includes("\n[llm]\n"), false, "no duplicate [llm] created");
    }
    const prof = '[llm]\n[ "llm" . "profiles" . \'scout\' ]\nmodel = "old-scout"\n';
    const nextProf = setKeyInSection(prof, "llm.profiles.scout", "model", "new-scout");
    assert.ok(nextProf.includes('model = "new-scout"'));
    assert.equal(nextProf.includes("[llm.profiles.scout]"), false);
  });

  test("[[...]] array-of-tables is a section boundary, not swallowed by [llm]", () => {
    const content = '[llm]\nmodel = "old"\n[[mcp.servers]]\nname = "srv1"\n';
    assert.equal(getSectionText(content, "llm"), '[llm]\nmodel = "old"');
    const restored = replaceSectionText(content, "llm", '[llm]\nmodel = "backup"');
    assert.ok(restored.includes('name = "srv1"'), "array section content preserved");
    assert.ok(restored.includes('model = "backup"'));
  });

  test("unsupported managed forms are rejected; unrelated dotted keys allowed", () => {
    const bad = [
      'llm = { model = "x" }\n',
      'llm.model = "x"\n',
      '[llm]\nprofiles.scout.model = "x"\n',
      '[llm]\nprofiles = { scout = { model = "x" } }\n',
      '[llm]\nprofiles.scout = { model = "x" }\n',
      '"llm" = { model = "x" }\n',
    ];
    for (const content of bad) {
      assert.throws(() => assertSupportedManagedForms(content), /unsupported TOML form/, JSON.stringify(content));
      assert.throws(() => setKeyInSection(content, "llm", "model", "new"), /unsupported TOML form/);
    }
    // 非受管範圍的點鍵（[llm] 內的 pricing）不應被拒絕
    assert.doesNotThrow(() => assertSupportedManagedForms('[llm]\npricing.input = 1\n'));
    const ok = setKeyInSection('[llm]\npricing.input = 1\nmodel = "old"\n', "llm", "model", "new");
    assert.ok(ok.includes("pricing.input = 1"));
    assert.ok(ok.includes('model = "new"'));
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

  test("multiline prompt with fake [llm]: real section patched, user prompt edits survive restore", async (t) => {
    const home = tmpHome(t);
    const original = [
      "[rules]",
      'system_prompt_append = """',
      "Here is an example:",
      "[llm]",
      'model = "example-only"',
      '"""',
      "[llm]",
      'base_url = "https://old.example/v1"',
      'model = "old-model"',
      "",
    ].join("\n");
    writeConfig(home, original);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    const applied = readConfig(home);
    assert.ok(applied.includes('model = "example-only"'), "prompt string content untouched");
    assert.ok(applied.includes('model = "gpt-test-1"'), "real [llm] patched");
    assert.ok(applied.includes('base_url = "http://127.0.0.1:8319/model"'));
    // 接管期間使用者編輯該字串，Restore 不得覆蓋
    const userEdited = applied.replace("Here is an example:", "Here is my edited example:");
    fs.writeFileSync(configPathOf(home), userEdited, "utf8");
    await restoreSelection(baseOptions(home, exec));
    const restored = readConfig(home);
    assert.ok(restored.includes("Here is my edited example:"));
    assert.ok(restored.includes('model = "old-model"'));
  });

  test("multiline api_key_command array: apply removes whole value, restore brings it back", async (t) => {
    const home = tmpHome(t);
    const original = [
      "[llm]",
      'base_url = "https://old.example/v1"',
      'model = "old-model"',
      "api_key_command = [",
      '  "pass",',
      '  "show",',
      "]",
      "",
      "[limits]",
      "max_context_tokens = 1",
      "",
    ].join("\n");
    writeConfig(home, original);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    const applied = readConfig(home);
    assert.equal(applied.includes("api_key_command"), false);
    assert.equal(applied.includes('"pass"'), false, "no orphan array lines after apply");
    assert.equal(applied.includes('"show"'), false);
    assert.ok(applied.includes('api_key_file = "~/.config/workbee/magpie.key"'));
    const state = readState(home);
    assert.ok(state.sections.llm.includes("api_key_command = ["), "backup keeps original multiline value");
    await restoreSelection(baseOptions(home, exec));
    assert.equal(readConfig(home), original, "restore is byte-identical incl. multiline array");
  });

  test("quoted [\"llm\"] header: apply patches in place without duplicate definition", async (t) => {
    const home = tmpHome(t);
    const original = '["llm"]\nbase_url = "https://old.example/v1"\nmodel = "old-model"\n';
    writeConfig(home, original);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    const applied = readConfig(home);
    assert.equal(applied.includes("\n[llm]\n"), false, "no duplicate [llm] header");
    assert.ok(applied.startsWith('["llm"]'));
    assert.ok(applied.includes('model = "gpt-test-1"'));
    await restoreSelection(baseOptions(home, exec));
    assert.equal(readConfig(home), original);
  });

  test("inline table / dotted managed forms: rejected before any file is written", async (t) => {
    const cases = [
      'llm = { model = "x", base_url = "https://old.example/v1" }\n[limits]\nmax_context_tokens = 1\n',
      'llm.model = "x"\n[limits]\nmax_context_tokens = 1\n',
      '[llm]\nmodel = "old"\nprofiles.scout.model = "x"\n',
      '[llm]\nmodel = "old"\nprofiles = { scout = { model = "x" } }\n',
    ];
    for (const content of cases) {
      const home = tmpHome(t);
      writeConfig(home, content);
      const { exec } = fakeExecFactory({});
      await assert.rejects(() => applySelection(baseSelection(), baseOptions(home, exec)), /unsupported TOML form/);
      assert.equal(readConfig(home), content, "config untouched");
      assert.equal(fs.existsSync(keyPathOf(home)), false, "no key file written");
      assert.equal(fs.existsSync(statePathOf(home)), false, "no state written");
    }
  });

  test("[[mcp.servers]] after [llm]: user edits there survive restore", async (t) => {
    const home = tmpHome(t);
    const original = '[llm]\nmodel = "old-model"\nbase_url = "https://old.example/v1"\n\n[[mcp.servers]]\nname = "srv1"\n';
    writeConfig(home, original);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    assert.ok(readConfig(home).includes('model = "gpt-test-1"'));
    const userEdited = readConfig(home).replace('name = "srv1"', 'name = "srv1-USEREDIT"');
    fs.writeFileSync(configPathOf(home), userEdited, "utf8");
    await restoreSelection(baseOptions(home, exec));
    const restored = readConfig(home);
    assert.ok(restored.includes('name = "srv1-USEREDIT"'), "[[mcp.servers]] edit kept");
    assert.ok(restored.includes('model = "old-model"'), "[llm] reverted");
  });

  test("host restart: fresh watcher with disconnected selection restores from state.json", async (t) => {
    const home = tmpHome(t);
    writeConfig(home, RICH_CONFIG);
    const { exec } = fakeExecFactory({});
    await applySelection(baseSelection(), baseOptions(home, exec));
    assert.equal(hasPendingState(home), true);
    assert.ok(readConfig(home).includes('model = "gpt-test-1"'));
    // 模擬 host 重啟：新 watcher 實例（lastAppliedKey 為 null），selection 檔不存在（已斷開）
    const watcher = watchSelection({
      homeDir: home,
      fs,
      applyOptions: { env: {}, platform: "linux", exec, log: () => {} },
      log: () => {},
    });
    try {
      await watcher.reconcile();
      await new Promise((r) => setTimeout(r, 20));
    } finally {
      watcher.close();
    }
    assert.ok(readConfig(home).includes('model = "old-model"'), "restored after host restart");
    assert.equal(fs.existsSync(statePathOf(home)), false, "state consumed");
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

  test("checkWslMirrored prefers .wslconfig, then wslinfo, else unknown", async (t) => {
    const home = tmpHome(t);
    fs.writeFileSync(path.join(home, ".wslconfig"), "[wsl2]\nnetworkingMode=mirrored\n", "utf8");
    const { exec: execNat } = fakeExecFactory({ wslNetworkingMode: "nat" });
    assert.equal(await checkWslMirrored({ exec: execNat, env: {}, homeDir: home }), "mirrored", ".wslconfig wins");
    fs.writeFileSync(path.join(home, ".wslconfig"), "[wsl2]\nnetworkingMode=NAT\n", "utf8");
    assert.equal(await checkWslMirrored({ exec: execNat, env: {}, homeDir: home }), "nat");
    const emptyHome = tmpHome(t);
    const { exec: execMirrored } = fakeExecFactory({ wslNetworkingMode: "mirrored" });
    assert.equal(await checkWslMirrored({ exec: execMirrored, env: {}, homeDir: emptyHome }), "mirrored", "wslinfo fallback");
    const { exec: execNone } = fakeExecFactory({});
    assert.equal(await checkWslMirrored({ exec: execNone, env: {}, homeDir: emptyHome }), "unknown", "conservative unknown");
  });

  test("WSL path/distro validation rejects shell-unsafe values", () => {
    assert.throws(() => validateWslPath("relative/path.toml"));
    assert.throws(() => validateWslPath("/home/tester/bad'path.toml"));
    assert.throws(() => validateWslPath("/home/tester/bad\npath.toml"));
    assert.equal(validateWslPath("/home/tester/.config/workbee/config.toml"), "/home/tester/.config/workbee/config.toml");
    assert.throws(() => validateWslDistro("Ubuntu; rm -rf /"));
    assert.equal(validateWslDistro("Ubuntu-24.04"), "Ubuntu-24.04");
    assert.equal(validateWslDistro(null), null);
  });

  test("WSL bridge: apply/restore read, write, validate and broker via wsl.exe", async (t) => {
    const home = tmpHome(t);
    const wslConfigPath = "/home/tester/.config/workbee/config.toml";
    const wslKeyPath = "/home/tester/.config/workbee/magpie.key";
    const { exec, calls, files, modes } = fakeWslExecFactory({
      files: { [wslConfigPath]: RICH_CONFIG },
      wslNetworkingMode: "mirrored",
    });
    const wslOptions = { homeDir: home, env: {}, platform: "win32", exec, workbeeBin: "workbee", log: () => {} };
    const res = await applySelection(baseSelection(), wslOptions);
    assert.equal(res.wsl.wslPath, wslConfigPath);
    const wslWritten = files.get(wslConfigPath);
    assert.ok(wslWritten.includes('model = "gpt-test-1"'), "patched inside WSL");
    assert.ok(wslWritten.includes('api_key_file = "~/.config/workbee/magpie.key"'));
    assert.equal(wslWritten.includes(SECRET_KEY), false, "secret not in WSL config");
    assert.equal(files.get(wslKeyPath), SECRET_KEY + "\n", "key written inside WSL");
    assert.equal(modes.get(wslKeyPath), "0600", "magpie.key chmod 0600 in WSL");
    assert.equal(modes.get(wslConfigPath), "0600");
    // 原生 Windows 側不得寫檔；state 只留本機且不含金鑰
    assert.equal(fs.existsSync(configPathOf(home)), false);
    assert.equal(fs.readFileSync(statePathOf(home), "utf8").includes(SECRET_KEY), false);
    // 橋接指令形狀：cat 讀取、sh -c 原子寫入、workbee 經 wsl.exe；金鑰只走 stdin
    assert.ok(calls.some((c) => c.cmd === "wsl.exe" && c.args.includes("cat") && c.args.includes(wslConfigPath)));
    const writeCalls = calls.filter((c) => c.args.includes("sh") && c.args.join(" ").includes("cat >"));
    assert.ok(writeCalls.length >= 2, "config and key both written via sh -c");
    assert.ok(writeCalls.some((c) => c.args.join(" ").includes('mv "$tmp"')));
    assert.ok(calls.some((c) => c.cmd === "wsl.exe" && c.args.includes("--") && c.args.includes("workbee") && c.args.join(" ").includes("config validate")));
    assert.ok(calls.some((c) => c.cmd === "wsl.exe" && c.args.join(" ").includes("broker status")));
    for (const c of calls) {
      assert.equal(c.args.join(" ").includes(SECRET_KEY), false, "secret must never appear in argv");
    }
    // 接管期間編輯 WSL 內其他區段，Restore 經橋接還原且保留該編輯
    files.set(wslConfigPath, wslWritten.replace('default = "editor"', 'default = "scout" # user edit'));
    const restored = await restoreSelection(wslOptions);
    assert.equal(restored.restored, true);
    const wslRestored = files.get(wslConfigPath);
    assert.ok(wslRestored.includes('model = "old-model"'), "[llm] reverted inside WSL");
    assert.ok(wslRestored.includes('default = "scout" # user edit'), "user edit kept inside WSL");
    assert.equal(files.has(wslKeyPath), false, "magpie.key removed inside WSL");
    assert.equal(fs.existsSync(statePathOf(home)), false, "native state consumed");
  });

  test("WSL bridge: explicit POSIX configPath works; unsafe path rejected before writes", async (t) => {
    const home = tmpHome(t);
    const wslConfigPath = "/home/tester/custom/workbee.toml";
    const { exec, files } = fakeWslExecFactory({ files: { [wslConfigPath]: RICH_CONFIG } });
    const res = await applySelection(baseSelection(), {
      homeDir: home, env: {}, platform: "win32", exec, configPath: wslConfigPath, log: () => {},
    });
    assert.equal(res.configPath, wslConfigPath);
    assert.ok(files.get(wslConfigPath).includes('model = "gpt-test-1"'));
    assert.equal(files.has("/home/tester/custom/magpie.key"), true);

    const home2 = tmpHome(t);
    const badPath = "/home/tester/bad'path/config.toml";
    const fake2 = fakeWslExecFactory({ files: {} });
    await assert.rejects(
      () => applySelection(baseSelection(), { homeDir: home2, env: {}, platform: "win32", exec: fake2.exec, configPath: badPath, log: () => {} }),
      /invalid WSL config path/,
    );
    assert.equal(fs.existsSync(statePathOf(home2)), false, "nothing written on unsafe WSL path");
    assert.equal(fake2.files.size, 0);
  });
});
