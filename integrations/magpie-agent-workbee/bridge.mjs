// bridge.mjs — Magpie selection.json to WorkBee config.toml lossless bridge (zero deps)
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import {
  MANAGED_SECTIONS,
  assertSupportedManagedForms,
  getSectionText,
  getSectionValue,
  replaceSectionText,
  setKeyInSection,
} from "./toml-patch.mjs";

const execFileAsync = promisify(execFile);
export const STATE_DIR_NAME = ".config/magpie-workbee";
export const STATE_FILE_NAME = "state.json";
export const SELECTION_FILE_NAME = "selection.json";
export const PROFILES_FILE_NAME = "profiles.json";
export const KEY_FILE_NAME = "magpie.key";
export const KEY_FILE_REF = "~/.config/workbee/magpie.key";

export function validateBaseUrl(baseUrl) {
  if (typeof baseUrl !== "string" || baseUrl.length === 0) {
    throw new Error("Magpie WorkBee bridge: gateway baseURL is missing");
  }
  if (/[\r\n]/.test(baseUrl)) {
    throw new Error("Magpie WorkBee bridge: baseURL must not contain line breaks");
  }
  let url;
  try { url = new URL(baseUrl); } catch { throw new Error("Magpie WorkBee bridge: invalid baseURL: " + baseUrl); }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error("Magpie WorkBee bridge: baseURL must use http or https");
  }
  if (url.username || url.password) {
    throw new Error("Magpie WorkBee bridge: baseURL must not embed credentials");
  }
  if (url.search) {
    throw new Error("Magpie WorkBee bridge: baseURL must not contain a query string");
  }
  return url.href.replace(/\/$/, "");
}

export function validateModelId(model) {
  if (typeof model !== "string" || model.trim().length === 0) {
    throw new Error("Magpie WorkBee bridge: model id is missing");
  }
  if (/[\u0000-\u001f\u007f"\\[\]#]/.test(model)) {
    throw new Error("Magpie WorkBee bridge: model id contains forbidden characters: " + JSON.stringify(model));
  }
  if (model.trim() !== model) {
    throw new Error("Magpie WorkBee bridge: model id must not have leading or trailing whitespace");
  }
  if (model.length > 256) {
    throw new Error("Magpie WorkBee bridge: model id is too long");
  }
  return model;
}

export function validateApiKey(key) {
  if (typeof key !== "string" || key.length === 0) {
    throw new Error("Magpie WorkBee bridge: gateway API key is missing");
  }
  if (!/^[\x21-\x7e]+$/.test(key)) {
    throw new Error("Magpie WorkBee bridge: gateway API key contains non-printable or whitespace characters");
  }
  return key;
}

function parseLooseString(raw) {
  if (raw === null || raw === undefined) return null;
  const t = String(raw).trim();
  if (t.length >= 2 && t[0] === '"' && t[t.length - 1] === '"') {
    try { return JSON.parse(t); } catch { return t.slice(1, -1); }
  }
  if (t.length >= 2 && t[0] === "'" && t[t.length - 1] === "'") return t.slice(1, -1);
  return t;
}

function sha256Hex(text) {
  return createHash("sha256").update(text ?? "", "utf8").digest("hex");
}

export function expandHome(p, homeDir) {
  if (p === "~") return homeDir;
  if (p.startsWith("~/")) return path.join(homeDir, p.slice(2));
  return p;
}

export function isAbsoluteOrTilde(p) {
  return typeof p === "string" && (p === "~" || p.startsWith("~/") || path.isAbsolute(p));
}

export function resolveWorkbeeConfigPath(options = {}) {
  const env = options.env ?? process.env;
  const homeDir = options.homeDir ?? os.homedir();
  const explicit = env.WORKBEE_CONFIG;
  if (explicit) {
    if (!isAbsoluteOrTilde(explicit)) {
      throw new Error("Magpie WorkBee bridge: WORKBEE_CONFIG must be an absolute path or start with ~/, got: " + explicit);
    }
    return expandHome(explicit, homeDir);
  }
  return path.join(homeDir, ".config", "workbee", "config.toml");
}

function atomicWriteFileSync(fsImpl, targetPath, content, mode) {
  const dir = path.dirname(targetPath);
  fsImpl.mkdirSync(dir, { recursive: true });
  const tmpPath = path.join(dir, ".magpie-workbee-tmp-" + process.pid + "-" + Math.random().toString(36).slice(2, 10));
  try {
    fsImpl.writeFileSync(tmpPath, content, { encoding: "utf8", mode });
    if (mode !== undefined) {
      try { fsImpl.chmodSync(tmpPath, mode); } catch {}
    }
    fsImpl.renameSync(tmpPath, targetPath);
  } catch (err) {
    try { fsImpl.unlinkSync(tmpPath); } catch {}
    throw err;
  }
}

function writeFileWithModeSync(fsImpl, targetPath, content, mode) {
  let preserveMode;
  try {
    const st = fsImpl.statSync(targetPath);
    preserveMode = st.mode & 0o777;
  } catch {}
  atomicWriteFileSync(fsImpl, targetPath, content, preserveMode ?? mode);
}

function defaultExec(cmd, args, opts = {}) {
  const execOpts = {
    timeout: opts.timeoutMs ?? 15000,
    windowsHide: true,
    maxBuffer: 10 * 1024 * 1024,
  };
  if (opts.input !== undefined) execOpts.input = opts.input;
  return execFileAsync(cmd, args, execOpts)
    .then((r) => ({ code: 0, stdout: r.stdout ?? "", stderr: r.stderr ?? "" }))
    .catch((err) => ({
      code: typeof err.code === "number" ? err.code : 1,
      stdout: err.stdout ?? "",
      stderr: (err.stderr ?? "") + (err.message ?? String(err)),
    }));
}

function parseJsonLoose(text) {
  try { return JSON.parse(text); } catch { return null; }
}

// ---------------------------------------------------------------------------
// WSL2 橋接（win32 → wsl.exe）
// ---------------------------------------------------------------------------

export function validateWslDistro(distro) {
  if (distro === null || distro === undefined || distro === "") return null;
  const d = String(distro);
  if (!/^[A-Za-z0-9._-]+$/.test(d)) {
    throw new Error("Magpie WorkBee bridge: invalid WSL distro name: " + JSON.stringify(distro));
  }
  return d;
}

// WSL 內路徑嚴格驗證：絕對 POSIX 路徑、無控制字元／換行／單引號（腳本內以單引號包覆）。
export function validateWslPath(p, label = "path") {
  if (
    typeof p !== "string" ||
    !p.startsWith("/") ||
    p.startsWith("//") ||
    /[\u0000-\u001f\u007f'\r\n]/.test(p)
  ) {
    throw new Error("Magpie WorkBee bridge: invalid WSL " + label + ": " + JSON.stringify(p));
  }
  return p;
}

function wslPrefix(distro) {
  const d = validateWslDistro(distro);
  return d ? ["-d", d] : [];
}

function wslDirname(p) {
  const idx = p.lastIndexOf("/");
  return idx <= 0 ? "/" : p.slice(0, idx);
}

function wslJoin(dir, name) {
  return dir === "/" ? "/" + name : dir.replace(/\/+$/, "") + "/" + name;
}

function isPosixAbsolutePath(p) {
  return typeof p === "string" && p.startsWith("/") && !/^[A-Za-z]:/.test(p);
}

export async function detectWslConfigPath(options = {}) {
  const platform = options.platform ?? process.platform;
  if (platform !== "win32") return null;
  const exec = options.exec ?? defaultExec;
  const env = options.env ?? process.env;
  const distro = validateWslDistro(options.distro ?? env.MAGPIE_WORKBEE_WSL_DISTRO ?? null);
  const wslArgs = distro ? ["-d", distro] : [];
  try {
    const probe = await exec("wsl.exe", [...wslArgs, "-e", "sh", "-c", 'printf %s "$HOME/.config/workbee/config.toml"'], {});
    if (!probe || probe.code !== 0) return null;
    const wslPath = String(probe.stdout ?? "").trim();
    if (!wslPath.startsWith("/")) return null;
    validateWslPath(wslPath, "config path");
    if (options.requireExists === false) return { distro, wslPath };
    const exists = await exec("wsl.exe", [...wslArgs, "-e", "test", "-f", wslPath], {});
    if (!exists || exists.code !== 0) return null;
    return { distro, wslPath };
  } catch {
    return null;
  }
}

export function buildWslNetworkWarning(baseUrl) {
  let hostname = "";
  try { hostname = new URL(baseUrl).hostname; } catch { return null; }
  const loopback = hostname === "127.0.0.1" || hostname === "localhost" || hostname === "::1" || hostname === "[::1]";
  if (!loopback) return null;
  return "Warning: the gateway binds to " + hostname + " on Windows; inside WSL2 without mirrored networking mode that address is not reachable. Enable Magpie 'Share on local network' or switch WSL to mirrored networking mode (.wslconfig: networkingMode=mirrored).";
}

// mirrored 判斷的可靠來源（依序）：
// 1) Windows 端 %USERPROFILE%\.wslconfig 的 networkingMode；
// 2) WSL 內 wslinfo --networking-mode；
// 都無法判斷時回傳 "unknown"，呼叫端維持保守警告。
export async function checkWslMirrored(options = {}) {
  const exec = options.exec ?? defaultExec;
  const env = options.env ?? process.env;
  const fsImpl = options.fs ?? fs;
  const homeDir = options.homeDir ?? env.USERPROFILE ?? os.homedir();
  try {
    const wslconfigPath = path.join(homeDir, ".wslconfig");
    if (fsImpl.existsSync(wslconfigPath)) {
      const text = fsImpl.readFileSync(wslconfigPath, "utf8");
      const m = /networkingMode\s*=\s*([A-Za-z]+)/i.exec(text);
      if (m) {
        const v = m[1].toLowerCase();
        if (v === "mirrored") return "mirrored";
        if (/^[a-z]+$/.test(v)) return v;
      }
    }
  } catch {}
  let distro = null;
  try { distro = validateWslDistro(options.distro ?? env.MAGPIE_WORKBEE_WSL_DISTRO ?? null); } catch { return "unknown"; }
  try {
    const r = await exec("wsl.exe", [...wslPrefix(distro), "--", "wslinfo", "--networking-mode"], {});
    if (r && r.code === 0) {
      const out = String(r.stdout ?? "").trim().toLowerCase();
      if (/\bmirrored\b/.test(out)) return "mirrored";
      if (/\bnat\b/.test(out)) return "nat";
      if (out) return out.split(/\s+/)[0];
    }
  } catch {}
  return "unknown";
}

async function wslReadFileOrNull(exec, distro, wslPath) {
  validateWslPath(wslPath, "config path");
  const prefix = wslPrefix(distro);
  const exists = await exec("wsl.exe", [...prefix, "--", "test", "-f", wslPath], {});
  if (!exists || exists.code !== 0) return null;
  const r = await exec("wsl.exe", [...prefix, "--", "cat", wslPath], {});
  if (!r || r.code !== 0) {
    throw new Error(
      "Magpie WorkBee bridge: failed to read WSL config via wsl.exe: " +
      String(r?.stderr ?? r?.stdout ?? "").trim().slice(0, 500),
    );
  }
  return String(r.stdout ?? "");
}

// 原子寫入：同目錄 tmp + chmod + mv，內容經 stdin 傳遞（不進 argv／行程列表）。
async function wslWriteFileAtomic(exec, distro, wslPath, content, mode = 0o600) {
  validateWslPath(wslPath, "path");
  const dir = wslDirname(wslPath);
  const suffix = Math.random().toString(36).slice(2, 10) + Date.now().toString(36);
  const tmpPath = validateWslPath(wslJoin(dir, ".magpie-workbee-tmp-" + process.pid + "-" + suffix), "temporary path");
  const modeStr = "0" + (mode & 0o777).toString(8).padStart(3, "0");
  const script =
    "umask 077; tmp='" + tmpPath + "'; trap 'rm -f \"$tmp\"' EXIT; " +
    "mkdir -p '" + dir + "'; cat > \"$tmp\" && chmod " + modeStr + " \"$tmp\" && mv \"$tmp\" '" + wslPath + "'";
  const r = await exec("wsl.exe", [...wslPrefix(distro), "--", "sh", "-c", script], { input: content });
  if (!r || r.code !== 0) {
    throw new Error(
      "Magpie WorkBee bridge: failed to write WSL file via wsl.exe: " +
      String(r?.stderr ?? r?.stdout ?? "").trim().slice(0, 500),
    );
  }
}

async function wslUnlinkFile(exec, distro, wslPath) {
  try {
    validateWslPath(wslPath, "path");
    await exec("wsl.exe", [...wslPrefix(distro), "--", "rm", "-f", "--", wslPath], {});
  } catch {}
}

// 設定檔存取抽象：原生模式走 fs，WSL 模式走 wsl.exe。金鑰與設定同規則。
function makeNativeStorage(fsImpl, configPath) {
  const keyFilePath = path.join(path.dirname(configPath), KEY_FILE_NAME);
  return {
    wsl: null,
    configPath,
    keyFilePath,
    async read() {
      return fsImpl.existsSync(configPath) ? fsImpl.readFileSync(configPath, "utf8") : null;
    },
    async writeConfig(content) {
      writeFileWithModeSync(fsImpl, configPath, content, 0o600);
    },
    async writeKey(content) {
      atomicWriteFileSync(fsImpl, keyFilePath, content, 0o600);
    },
    async removeConfig() {
      try { fsImpl.unlinkSync(configPath); } catch {}
    },
    async removeKey() {
      try { fsImpl.unlinkSync(keyFilePath); } catch {}
    },
  };
}

function makeWslStorage(exec, wsl) {
  const configPath = wsl.wslPath;
  const keyFilePath = wslJoin(wslDirname(configPath), KEY_FILE_NAME);
  return {
    wsl,
    configPath,
    keyFilePath,
    async read() {
      return wslReadFileOrNull(exec, wsl.distro, configPath);
    },
    async writeConfig(content) {
      await wslWriteFileAtomic(exec, wsl.distro, configPath, content, 0o600);
    },
    async writeKey(content) {
      await wslWriteFileAtomic(exec, wsl.distro, keyFilePath, content, 0o600);
    },
    async removeConfig() {
      await wslUnlinkFile(exec, wsl.distro, configPath);
    },
    async removeKey() {
      await wslUnlinkFile(exec, wsl.distro, keyFilePath);
    },
  };
}

// 解析目標：win32 且未指定 configPath 時，原生檔不存在才探測 WSL；
// 明確指定的 POSIX 絕對路徑（win32）視為 WSL 內路徑；其餘為原生路徑。
async function resolveConfigStorage(options, { requireWslExists }) {
  const fsImpl = options.fs;
  const env = options.env;
  const homeDir = options.homeDir;
  const platform = options.platform;
  const exec = options.exec;
  if (platform === "win32" && options.configPath && isPosixAbsolutePath(options.configPath) && !fsImpl.existsSync(options.configPath)) {
    const distro = validateWslDistro(options.wslDistro ?? env.MAGPIE_WORKBEE_WSL_DISTRO ?? null);
    validateWslPath(options.configPath, "config path");
    return makeWslStorage(exec, { distro, wslPath: options.configPath });
  }
  const nativePath = options.configPath ?? resolveWorkbeeConfigPath({ env, homeDir });
  if (platform === "win32" && !options.configPath && !fsImpl.existsSync(nativePath)) {
    const wsl = await detectWslConfigPath({ platform, exec, env, distro: options.wslDistro, requireExists: requireWslExists });
    if (wsl) return makeWslStorage(exec, wsl);
  }
  return makeNativeStorage(fsImpl, nativePath);
}

// workbee 指令執行抽象：WSL 模式經 wsl.exe -- <bin> ...，原生模式直接執行。
function makeWorkbeeRunner(exec, workbeeBin, wsl) {
  if (!wsl) return (args) => exec(workbeeBin, args, {});
  if (!/^[A-Za-z0-9._\/-]+$/.test(workbeeBin)) {
    throw new Error("Magpie WorkBee bridge: invalid workbee binary for WSL execution: " + JSON.stringify(workbeeBin));
  }
  const distro = wsl.distro;
  return (args) => exec("wsl.exe", [...wslPrefix(distro), "--", workbeeBin, ...args], {});
}

function stateDirPath(homeDir) { return path.join(homeDir, STATE_DIR_NAME); }
function stateFilePath(homeDir) { return path.join(stateDirPath(homeDir), STATE_FILE_NAME); }
function profilesFilePath(homeDir) { return path.join(stateDirPath(homeDir), PROFILES_FILE_NAME); }

export function hasPendingState(homeDir, fsImpl = fs) {
  try { return fsImpl.existsSync(stateFilePath(homeDir)); } catch { return false; }
}

function readJsonFile(fsImpl, filePath) {
  try {
    const raw = fsImpl.readFileSync(filePath, "utf8");
    return raw.trim() ? JSON.parse(raw) : null;
  } catch { return null; }
}

function readProfiles(fsImpl, homeDir, options) {
  const fromOptions = {};
  if (options.scout !== undefined) fromOptions.scout = options.scout;
  if (options.verifier !== undefined) fromOptions.verifier = options.verifier;
  if (options.protocol !== undefined) fromOptions.protocol = options.protocol;
  if (Object.keys(fromOptions).length > 0) return fromOptions;
  const fileProfiles = readJsonFile(fsImpl, profilesFilePath(homeDir));
  return fileProfiles ?? {};
}

function buildState(originalContent, existedBefore) {
  const sections = {};
  for (const name of MANAGED_SECTIONS) {
    sections[name] = getSectionText(originalContent, name);
  }
  return {
    version: 1,
    existedBefore,
    originalHash: existedBefore ? sha256Hex(originalContent) : null,
    sections,
    replaced: {
      apiKeyEnv: parseLooseString(getSectionValue(originalContent, "llm", "api_key_env")),
      apiKeyCommand: getSectionValue(originalContent, "llm", "api_key_command"),
      apiKeyFile: parseLooseString(getSectionValue(originalContent, "llm", "api_key_file")),
      protocol: parseLooseString(getSectionValue(originalContent, "llm", "protocol")),
    },
    createdAt: new Date().toISOString(),
  };
}

function loadOrCreateState(fsImpl, homeDir, originalContent, existedBefore) {
  const statePath = stateFilePath(homeDir);
  const existing = readJsonFile(fsImpl, statePath);
  if (existing && existing.sections) return { state: existing, created: false };
  const state = buildState(originalContent, existedBefore);
  atomicWriteFileSync(fsImpl, statePath, JSON.stringify(state, null, 2) + "\n", 0o600);
  return { state, created: true };
}

function resolveSelection(selection) {
  if (!selection || typeof selection !== "object") {
    throw new Error("Magpie WorkBee bridge: selection is empty");
  }
  const gateway = selection.gateway ?? {};
  const baseURL = validateBaseUrl(gateway.baseURL ?? gateway.baseUrl ?? selection.baseURL);
  const model = validateModelId(selection.model);
  const key = validateApiKey(gateway.key ?? selection.key);
  const catalogIds = Array.isArray(selection.catalogIds) ? selection.catalogIds.map(String) : [];
  return { baseURL, model, key, catalogIds };
}

function applyManaged(content, resolved, profiles, keyFileRef, log) {
  let out = content ?? "";
  out = setKeyInSection(out, "llm", "base_url", resolved.baseURL, { create: true });
  out = setKeyInSection(out, "llm", "model", resolved.model);
  out = setKeyInSection(out, "llm", "protocol", "openai_chat");
  out = setKeyInSection(out, "llm", "api_key_file", keyFileRef);
  out = setKeyInSection(out, "llm", "api_key_env", null);
  out = setKeyInSection(out, "llm", "api_key_command", null);
  const writeProfile = (role, modelId) => {
    if (modelId === undefined || modelId === null || modelId === "") return;
    validateModelId(String(modelId));
    if (resolved.catalogIds.length > 0 && !resolved.catalogIds.includes(String(modelId))) {
      log("warn", "profile " + role + " model " + modelId + " is not in catalogIds; skipped");
      return;
    }
    out = setKeyInSection(out, "llm.profiles." + role, "model", String(modelId), { create: true, insertAfterSection: "llm" });
  };
  writeProfile("scout", profiles.scout);
  writeProfile("verifier", profiles.verifier);
  if (profiles.protocol !== undefined && profiles.protocol !== null && profiles.protocol !== "") {
    if (String(profiles.protocol) === "openai_chat") {
      out = setKeyInSection(out, "llm", "protocol", "openai_chat");
    } else {
      log("warn", "profiles protocol " + String(profiles.protocol) + " is not openai_chat; ignored");
    }
  }
  if (out.length > 0 && !out.endsWith("\n")) out += "\n";
  return out;
}

async function maybeRestartIdleBroker(runWorkbee, log) {
  try {
    const statusRes = await runWorkbee(["broker", "status", "--json"]);
    if (!statusRes || statusRes.code !== 0) {
      log("warn", "workbee broker status failed; broker restart skipped");
      return { restarted: false, reason: "status-unavailable" };
    }
    const status = parseJsonLoose(statusRes.stdout);
    const running = status && (status.running === true || typeof status.pid === "number");
    if (!running) {
      log("info", "workbee broker is not running; no restart needed");
      return { restarted: false, reason: "not-running" };
    }
    const psRes = await runWorkbee(["ps", "--json"]);
    let activeCount = 0;
    if (psRes && psRes.code === 0) {
      const list = parseJsonLoose(psRes.stdout);
      if (Array.isArray(list)) {
        activeCount = list.filter((s) => s && (s.state === "queued" || s.state === "running")).length;
      }
    }
    if (typeof status.activeSessions === "number") {
      activeCount = Math.max(activeCount, status.activeSessions);
    }
    if (activeCount > 0) {
      log("warn", "workbee bees are still running (" + activeCount + "); broker restart skipped - run workbee broker restart after they finish");
      return { restarted: false, reason: "bees-running", activeCount };
    }
    const restartRes = await runWorkbee(["broker", "restart"]);
    if (restartRes && restartRes.code === 0) {
      log("info", "workbee broker restarted (idle)");
      return { restarted: true };
    }
    log("warn", "workbee broker restart failed; run workbee broker restart manually");
    return { restarted: false, reason: "restart-failed" };
  } catch (err) {
    log("warn", "broker check failed: " + (err?.message ?? String(err)));
    return { restarted: false, reason: "check-failed" };
  }
}

export async function applySelection(selection, options = {}) {
  const fsImpl = options.fs ?? fs;
  const env = options.env ?? process.env;
  const homeDir = options.homeDir ?? os.homedir();
  const platform = options.platform ?? process.platform;
  const exec = options.exec ?? defaultExec;
  const log = options.log ?? ((level, msg) => { try { (level === "warn" ? console.warn : console.log)("[magpie-workbee] " + msg); } catch {} });
  const workbeeBin = options.workbeeBin ?? "workbee";

  const resolved = resolveSelection(selection);
  const storageOptions = { fs: fsImpl, env, homeDir, platform, exec, configPath: options.configPath, wslDistro: options.wslDistro };
  const storage = await resolveConfigStorage(storageOptions, { requireWslExists: true });
  const wsl = storage.wsl;
  // runner 先建立：WSL 模式下 workbeeBin 不合法時在任何寫入前拒絕。
  const runWorkbee = makeWorkbeeRunner(exec, workbeeBin, wsl);
  const configPath = storage.configPath;
  const keyFilePath = storage.keyFilePath;

  if (wsl) {
    const mirrored = await checkWslMirrored({ exec, env, distro: wsl.distro, homeDir, fs: fsImpl, platform });
    const warning = buildWslNetworkWarning(resolved.baseURL);
    if (warning && mirrored !== "mirrored") log("warn", warning);
  }

  const originalContent = await storage.read();
  const existedBefore = originalContent !== null;

  // 寫入前偵測不支援形式並拒絕：不寫 config、不寫 state、不寫金鑰檔。
  assertSupportedManagedForms(originalContent ?? "");

  const profiles = readProfiles(fsImpl, homeDir, options);
  const patched = applyManaged(originalContent ?? "", resolved, profiles, KEY_FILE_REF, log);

  const loaded = loadOrCreateState(fsImpl, homeDir, originalContent ?? "", existedBefore);
  const state = loaded.state;

  await storage.writeKey(resolved.key + "\n");
  await storage.writeConfig(patched);

  let validated = false;
  try {
    const v = await runWorkbee(["config", "validate"]);
    if (v && v.code === 0) {
      validated = true;
    } else {
      log("error", "workbee config validate failed: " + String(v?.stderr ?? v?.stdout ?? "").trim().slice(0, 500));
    }
  } catch (err) {
    log("error", "workbee config validate could not run: " + (err?.message ?? String(err)));
  }
  if (!validated) {
    let rolled = originalContent ?? "";
    for (const name of MANAGED_SECTIONS) {
      rolled = replaceSectionText(rolled, name, state.sections?.[name] ?? null);
    }
    if (!existedBefore) {
      await storage.removeConfig();
    } else {
      await storage.writeConfig(rolled);
    }
    await storage.removeKey();
    throw new Error("Magpie WorkBee bridge: workbee config validate failed; rolled back. See log above for the reason.");
  }

  const broker = await maybeRestartIdleBroker(runWorkbee, log);
  return { applied: true, configPath, keyFilePath, state: { existedBefore }, broker, wsl };
}

export async function restoreSelection(options = {}) {
  const fsImpl = options.fs ?? fs;
  const env = options.env ?? process.env;
  const homeDir = options.homeDir ?? os.homedir();
  const platform = options.platform ?? process.platform;
  const exec = options.exec ?? defaultExec;
  const log = options.log ?? ((level, msg) => { try { (level === "warn" ? console.warn : console.log)("[magpie-workbee] " + msg); } catch {} });
  const workbeeBin = options.workbeeBin ?? "workbee";

  // Restore 與 Apply 共用同一套 WSL 守衛與路徑解析（requireExists=false：
  // 設定檔在接管期間被刪時仍須能還原備份區段）。
  const storageOptions = { fs: fsImpl, env, homeDir, platform, exec, configPath: options.configPath, wslDistro: options.wslDistro };
  const storage = await resolveConfigStorage(storageOptions, { requireWslExists: false });
  const runWorkbee = makeWorkbeeRunner(exec, workbeeBin, storage.wsl);
  const configPath = storage.configPath;
  const keyFilePath = storage.keyFilePath;

  const state = readJsonFile(fsImpl, stateFilePath(homeDir));

  if (!state || !state.sections) {
    await storage.removeKey();
    return { restored: false, reason: "no-state" };
  }

  const current = await storage.read();
  let out = current ?? "";
  for (const name of MANAGED_SECTIONS) {
    out = replaceSectionText(out, name, state.sections[name] ?? null);
  }
  if (out.length > 0 && !out.endsWith("\n")) out += "\n";
  const stripped = out.replace(/\s/g, "");
  if (!state.existedBefore && stripped.length === 0) {
    await storage.removeConfig();
  } else if (current !== null || out.length > 0) {
    await storage.writeConfig(out);
  }
  await storage.removeKey();

  const broker = await maybeRestartIdleBroker(runWorkbee, log);
  try { fsImpl.unlinkSync(stateFilePath(homeDir)); } catch {}
  return { restored: true, configPath, broker };
}

export function isSelectionDisconnected(sel) {
  if (!sel || typeof sel !== "object") return true;
  const gw = sel.gateway ?? {};
  const base = gw.baseURL ?? gw.baseUrl ?? sel.baseURL;
  const key = gw.key ?? sel.key;
  return !base || !key || !sel.model;
}
