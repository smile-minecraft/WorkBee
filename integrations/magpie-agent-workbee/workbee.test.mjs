// workbee.test.mjs - Magpie WorkBee plugin descriptor tests (node --test / bun test compatible)
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { describe, test } from "node:test";

import { agent, connect } from "./workbee.agent.js";

const here = path.dirname(fileURLToPath(import.meta.url));
const pkg = JSON.parse(fs.readFileSync(path.join(here, "package.json"), "utf8"));
const SECRET_KEY = "bad key with space";

function selection(gatewayExtra = {}, modelExtra = {}) {
  return {
    gateway: { v1: "http://127.0.0.1:3425/v1", key: "sk-abc_123+/=XYZ", ...gatewayExtra },
    model: { id: "group/default", context: 128000, ...modelExtra },
    models: [{ id: "group/default" }, { id: "scout-model" }],
  };
}

function dataUriBytes(uri) {
  assert.match(uri, /^data:image\/svg\+xml/);
  const comma = uri.indexOf(",");
  assert.ok(comma > 0, "data URI must have a payload separator");
  const meta = uri.slice(0, comma);
  const payload = uri.slice(comma + 1);
  if (meta.endsWith(";base64")) return Buffer.from(payload, "base64");
  return Buffer.from(decodeURIComponent(payload), "utf8");
}

describe("sandbox descriptor", () => {
  test("workbee.agent.js uses no host APIs and exports agent + connect", () => {
    const src = fs.readFileSync(path.join(here, "workbee.agent.js"), "utf8");
    assert.equal(/\bimport\b/.test(src), false, "must not contain import");
    assert.equal(/\brequire\b/.test(src), false, "must not contain require");
    assert.equal(src.includes("process"), false, "must not contain process");
    assert.equal(src.includes("Bun"), false, "must not contain Bun");
    assert.equal(src.includes("node:"), false, "must not contain node:");
    assert.equal(typeof agent, "object");
    assert.equal(typeof connect, "function");
  });

  test("descriptor edits config.toml with dot paths and declares the Library layout", () => {
    assert.equal(agent.id, "workbee");
    assert.equal(agent.name, "WorkBee");
    assert.equal(agent.bin, "workbee");
    assert.equal(agent.dir, "~/.config/workbee");
    assert.equal(agent.config, "~/.config/workbee/config.toml");
    assert.equal(agent.format, "toml");
    assert.equal(agent.model, "llm.model");
    assert.deepEqual(agent.ua, ["workbee"]);
    assert.equal(agent.wsl, true);
    assert.deepEqual(agent.library, {
      instructions: "~/.config/workbee/managed/AGENTS.md",
      mcp: "~/.config/workbee/managed/mcp.json",
      mcpFormat: "claude",
      skills: "~/.config/workbee/managed/skills",
    });
    assert.ok(["claude", "codex", "gemini", "opencode"].includes(agent.library.mcpFormat));
  });

  test("notice covers the idle broker and the editor MCP policy", () => {
    assert.equal(typeof agent.notice, "string");
    for (const text of ["workbee broker restart", "scout", "verifier", "[mcp.policy.<name>]", "Disconnect"]) {
      assert.ok(agent.notice.includes(text), `notice must mention ${text}`);
    }
  });

  test("icon is the repository logo, inline in both the descriptor and package.json", () => {
    const pluginIcon = fs.readFileSync(path.join(here, "assets", "icon.svg"));
    const repoIcon = fs.readFileSync(path.join(here, "..", "..", "assets", "workbee-color.svg"));
    assert.deepEqual(pluginIcon, repoIcon, "plugin icon must come from assets/workbee-color.svg");
    assert.equal(pkg.magpie.icon, agent.icon, "descriptor and package icon must match");
    assert.ok(Buffer.byteLength(pkg.magpie.icon, "utf8") <= 1024 * 1024, "icon must be <= 1MB");
    assert.deepEqual(dataUriBytes(agent.icon), pluginIcon);
    assert.deepEqual(dataUriBytes(pkg.magpie.icon), pluginIcon);
  });
});

describe("connect", () => {
  test("returns only the three dot-path keys with the gateway values", () => {
    assert.deepEqual(connect(selection()), {
      "llm.base_url": "http://127.0.0.1:3425/v1",
      "llm.protocol": "openai_chat",
      "llm.api_key": "sk-abc_123+/=XYZ",
    });
    assert.deepEqual(connect(selection({ v1: "https://gateway.example/v1/" })), {
      "llm.base_url": "https://gateway.example/v1",
      "llm.protocol": "openai_chat",
      "llm.api_key": "sk-abc_123+/=XYZ",
    });
    assert.equal(connect(selection({ v1: "http://[::1]:3425/v1" }))["llm.base_url"], "http://[::1]:3425/v1");
  });

  test("rejects missing gateway, URL, key and model id", () => {
    assert.throws(() => connect(null), /gateway\.v1 is required/);
    assert.throws(() => connect({}), /gateway\.v1 is required/);
    assert.throws(() => connect(selection({ v1: "" })), /gateway\.v1 is required/);
    assert.throws(() => connect(selection({ key: "" })), /gateway\.key is required/);
    assert.throws(() => connect(selection({}, { id: "" })), /model\.id is required/);
    assert.throws(() => connect({ gateway: { v1: "http://h/v1", key: "k" } }), /model\.id is required/);
  });

  test("rejects non-http(s), credentialed, queried and control-character URLs", () => {
    for (const bad of [
      "ftp://host/v1",
      "http://user:pass@host/v1",
      "http://user@host/v1",
      "http://host/v1?key=x",
      "http://host/v1\n[evil]",
      " http://host/v1",
      "http://host:abc/v1",
      "not-a-url",
      "",
    ]) {
      assert.throws(() => connect(selection({ v1: bad })), undefined, JSON.stringify(bad));
    }
  });

  test("rejects unsafe model ids", () => {
    for (const bad of ['a"b', "a\nb", "a[b", "a]b", "a#b", "a\\b", " lead", "trail ", "a\tb", "x".repeat(257), ""]) {
      assert.throws(() => connect(selection({}, { id: bad })), undefined, JSON.stringify(bad));
    }
    assert.equal(connect(selection({}, { id: "openai/gpt-5:free" }))["llm.base_url"], "http://127.0.0.1:3425/v1");
  });

  test("rejects non-printable keys without echoing the key", () => {
    for (const bad of [SECRET_KEY, "line1\nline2", "", "tab\there", "nul\u0000key", "公開金鑰"]) {
      let error = null;
      try {
        connect(selection({ key: bad }));
      } catch (err) {
        error = err;
      }
      assert.ok(error instanceof Error, JSON.stringify(bad));
      if (bad) {
        assert.equal(String(error.message).includes(bad), false, "the key must not appear in the error");
      }
    }
    assert.equal(connect(selection({ key: "sk-abc+/=XYZ" }))["llm.api_key"], "sk-abc+/=XYZ");
  });
});

describe("package metadata", () => {
  test("version, keywords and published files are ready for 0.4.0", () => {
    assert.equal(pkg.name, "magpie-agent-workbee");
    assert.equal(pkg.version, "0.4.0");
    assert.equal(pkg.type, "module");
    assert.equal(pkg.license, "MIT OR Apache-2.0");
    assert.equal(Object.hasOwn(pkg, "main"), false, "there is no plugin host entry point");
    assert.deepEqual(pkg.files, ["workbee.agent.js", "assets/icon.svg", "README.md", "LICENSE-MIT", "LICENSE-APACHE"]);
    assert.equal(pkg.magpie.agent, "./workbee.agent.js");
    for (const keyword of ["magpie", "magpie-agent", "magpie-plugin", "workbee"]) {
      assert.ok(pkg.keywords.includes(keyword), `keywords must include ${keyword}`);
    }
    assert.ok(pkg.magpie.name.length > 0);
    for (const lang of ["en", "zh"]) {
      assert.ok(pkg.magpie.summary[lang].length > 0, `summary.${lang} is missing`);
      assert.ok(Buffer.byteLength(pkg.magpie.summary[lang], "utf8") <= 300, `summary.${lang} exceeds 300 bytes`);
      assert.match(pkg.magpie.summary[lang], /MCP/);
    }
    assert.match(pkg.magpie.summary.en, /models/i);
    assert.match(pkg.magpie.summary.en, /skills/i);
    assert.match(pkg.magpie.summary.zh, /模型/);
    assert.match(pkg.magpie.summary.zh, /技能/);
  });

  test("the bridge files are gone", () => {
    for (const file of ["index.mjs", "bridge.mjs", "toml-patch.mjs"]) {
      assert.equal(fs.existsSync(path.join(here, file)), false, `${file} must not ship`);
    }
  });
});
