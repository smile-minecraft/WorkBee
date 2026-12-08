// index.mjs - Magpie Bun plugin host entry (zero deps).
// Starts the selection.json bridge watcher and registers exit restore.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  STATE_DIR_NAME,
  SELECTION_FILE_NAME,
  applySelection,
  hasPendingState,
  restoreSelection,
  isSelectionDisconnected,
} from "./bridge.mjs";

function defaultHomeDir() {
  return os.homedir();
}

function selectionPathFor(homeDir) {
  return path.join(homeDir, STATE_DIR_NAME, SELECTION_FILE_NAME);
}

function readSelection(fsImpl, selectionPath) {
  try {
    const raw = fsImpl.readFileSync(selectionPath, "utf8");
    if (!raw.trim()) return null;
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

// 監看 selection.json：有連線資訊 -> Apply；失去連線資訊 -> Restore（冪等）。
export function watchSelection(options = {}) {
  const fsImpl = options.fs ?? fs;
  const homeDir = options.homeDir ?? defaultHomeDir();
  const selectionPath = options.selectionPath ?? selectionPathFor(homeDir);
  const applyOpts = options.applyOptions ?? {};
  const log = options.log ?? ((level, msg) => {
    try { (level === "warn" || level === "error" ? console.warn : console.log)("[magpie-workbee] " + msg); } catch {}
  });

  let closed = false;
  let lastAppliedKey = null;
  let timer = null;

  async function reconcile() {
    if (closed) return;
    const sel = readSelection(fsImpl, selectionPath);
    try {
      if (isSelectionDisconnected(sel)) {
        // 以 state.json 是否存在判斷是否需要還原，而非本次行程是否套用過：
        // host 重啟後 lastAppliedKey 已歸零，但接管前的備份仍在 state.json，
        // selection 已斷開時必須照樣還原並消費 state。
        const effectiveHomeDir = applyOpts.homeDir ?? homeDir;
        const effectiveFs = applyOpts.fs ?? fsImpl;
        if (lastAppliedKey !== null || hasPendingState(effectiveHomeDir, effectiveFs)) {
          lastAppliedKey = null;
          await restoreSelection({ homeDir, fs: fsImpl, ...applyOpts });
          log("info", "selection disconnected; restored original WorkBee [llm] section");
        }
        return;
      }
      const key = JSON.stringify(sel);
      if (key === lastAppliedKey) return;
      lastAppliedKey = key;
      await applySelection(sel, { homeDir, fs: fsImpl, ...applyOpts });
      log("info", "applied Magpie selection to WorkBee config");
    } catch (err) {
      log("error", "bridge reconcile failed: " + (err?.message ?? String(err)));
    }
  }

  function schedule() {
    if (closed || timer) return;
    timer = setTimeout(() => {
      timer = null;
      reconcile();
    }, 50);
    if (timer.unref) timer.unref();
  }

  let watcher = null;
  try {
    fsImpl.mkdirSync(path.dirname(selectionPath), { recursive: true });
    watcher = fsImpl.watch(path.dirname(selectionPath), { persistent: false }, (_event, filename) => {
      if (!filename || String(filename) === SELECTION_FILE_NAME) schedule();
    });
    watcher.on?.("error", () => {});
  } catch {
    watcher = null;
  }

  // 首次協調（host 啟動時若已有 selection 立即套用）
  reconcile();

  return {
    selectionPath,
    reconcile,
    close() {
      closed = true;
      if (timer) { clearTimeout(timer); timer = null; }
      try { watcher?.close?.(); } catch {}
    },
  };
}

let activeBridge = null;

// Magpie plugin host 入口：host 載入本模組即啟動監看，並註冊 exit 還原。
export function start() {
  if (activeBridge) return activeBridge;
  activeBridge = watchSelection();
  process.once("exit", () => {
    try {
      // exit 還原為同步 best-effort：selection 失去連線時由 restore 走同步檔案路徑。
      const homeDir = defaultHomeDir();
      const sel = readSelection(fs, selectionPathFor(homeDir));
      if (isSelectionDisconnected(sel)) {
        // 同步還原核心：直接呼叫 restoreSelection 的同步檔案邏輯（此處以 fire-and-forget 保證不阻塞退出）。
        restoreSelection({ homeDir }).catch(() => {});
      }
    } catch {
      // 退出路徑絕不拋錯
    }
  });
  return activeBridge;
}

// 模組被直接執行（node index.mjs）時也啟動，供本機手動驗證。
const isMain = (() => {
  try {
    return process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch {
    return false;
  }
})();
if (isMain) start();

export default { start, watchSelection };
