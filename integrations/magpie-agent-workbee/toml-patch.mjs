// toml-patch.mjs — 無損局部 TOML 修補（零依賴）
//
// 只定位 [llm] 與 [llm.profiles.scout] / [llm.profiles.verifier] 區段內的鍵值行，
// 其餘所有位元組（註解、空行、其他區段、引號風格）原樣保留。
// 值一律以 TOML 基本字串（雙引號、跳脫）寫出，避免注入。

export const MANAGED_SECTIONS = ["llm", "llm.profiles.scout", "llm.profiles.verifier"];

// 區段標題行：容許前後空白與行尾註解。
const SECTION_RE = /^\s*\[([^\]]+)\]\s*(#.*)?$/;

function normalizeSectionName(raw) {
  // 去除標題內空白；點分隔的每個部份各自 trim（容許 "[ llm . profiles . scout ]"）。
  return raw.split(".").map((p) => p.trim()).join(".");
}

function parseSections(lines) {
  // 回傳 [{ name, headerIndex, endIndex }]；endIndex 為下一區段標題行索引（不含），無則 lines.length。
  const sections = [];
  for (let i = 0; i < lines.length; i++) {
    const m = SECTION_RE.exec(lines[i]);
    if (m) sections.push({ name: normalizeSectionName(m[1]), headerIndex: i, endIndex: lines.length });
  }
  for (let i = 0; i < sections.length; i++) {
    sections[i].endIndex = i + 1 < sections.length ? sections[i + 1].headerIndex : lines.length;
  }
  return sections;
}

// 鍵值行解析：key = value，key 可帶引號；value 以第一個 '=' 之後為準，註解需在值之後才算。
function matchKeyLine(line) {
  const m = /^\s*("(?:[^"\\]|\\.)*"|'(?:[^']*)'|[A-Za-z0-9_-]+)\s*=/.exec(line);
  if (!m) return null;
  let key = m[1];
  if (key.length >= 2 && (key[0] === '"' || key[0] === "'")) key = key.slice(1, -1);
  return { key, matchLength: m[0].length };
}

// 保留行尾註解（值之後、非字串內的 '#' 起）。簡化策略：去掉值字串後再找 '#'。
function trailingCommentOf(line, eqEnd) {
  const rest = line.slice(eqEnd);
  let inStr = null;
  for (let i = 0; i < rest.length; i++) {
    const ch = rest[i];
    if (inStr) {
      if (inStr === '"' && ch === "\\") { i++; continue; }
      if (ch === inStr) inStr = null;
      continue;
    }
    if (ch === '"' || ch === "'") { inStr = ch; continue; }
    if (ch === "#") {
      let start = i;
      while (start > 0 && (rest[start - 1] === " " || rest[start - 1] === "\t")) start--;
      return rest.slice(start);
    }
  }
  return "";
}

export function tomlEscapeString(value) {
  return '"' + String(value)
    .replace(/\\/g, "\\\\")
    .replace(/"/g, '\\"')
    .replace(/\n/g, "\\n")
    .replace(/\r/g, "\\r")
    .replace(/\t/g, "\\t")
    .replace(/[\u0000-\u001f\u007f]/g, (c) => "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0")) + '"';
}

export function getSectionText(content, sectionName) {
  // 回傳該區段完整原文（含標題行），不存在回傳 null。
  if (!content) return null;
  const lines = content.split("\n");
  const sec = parseSections(lines).find((s) => s.name === sectionName);
  if (!sec) return null;
  return lines.slice(sec.headerIndex, sec.endIndex).join("\n");
}

export function getSectionValue(content, sectionName, key) {
  // 回傳該區段內鍵的原始值字串（去除值後註解與前後空白）；不存在回傳 null。
  if (!content) return null;
  const lines = content.split("\n");
  const sec = parseSections(lines).find((s) => s.name === sectionName);
  if (!sec) return null;
  for (let i = sec.headerIndex + 1; i < sec.endIndex; i++) {
    const km = matchKeyLine(lines[i]);
    if (km && km.key === key) {
      const raw = lines[i].slice(km.matchLength);
      const comment = trailingCommentOf(lines[i], km.matchLength);
      const valuePart = comment ? raw.slice(0, raw.length - comment.length) : raw;
      return valuePart.trim();
    }
  }
  return null;
}

// 在指定區段內設定／移除鍵；區段不存在時依 options.create 建立（插在父區段之後或檔案末尾）。
// options: { create?: boolean, insertAfterSection?: string }
export function setKeyInSection(content, sectionName, key, value, options = {}) {
  const remove = value === null || value === undefined;
  const lines = content ? content.split("\n") : [];
  let sections = parseSections(lines);
  let sec = sections.find((s) => s.name === sectionName);

  if (!sec) {
    if (remove || !options.create) return content;
    const header = "[" + sectionName + "]";
    let insertAt = lines.length;
    // 檔案末尾若為空行陣列尾端（結尾換行造成），標題插在最後一個非空內容之後並補一空行。
    if (options.insertAfterSection) {
      const parent = sections.find((s) => s.name === options.insertAfterSection);
      if (parent) insertAt = parent.endIndex;
    } else {
      while (insertAt > 0 && lines[insertAt - 1] === "") insertAt--;
      if (insertAt > 0 && lines[insertAt - 1] !== "") {
        lines.splice(insertAt, 0, "");
        insertAt++;
      }
    }
    lines.splice(insertAt, 0, header);
    sec = { name: sectionName, headerIndex: insertAt, endIndex: insertAt + 1 };
    sections = parseSections(lines);
    sec = sections.find((s) => s.name === sectionName);
  }

  // 在區段範圍內找鍵行（只認第一個符合者）。
  let keyIndex = -1;
  for (let i = sec.headerIndex + 1; i < sec.endIndex; i++) {
    const km = matchKeyLine(lines[i]);
    if (km && km.key === key) { keyIndex = i; break; }
  }

  if (remove) {
    if (keyIndex >= 0) lines.splice(keyIndex, 1);
    return lines.join("\n");
  }

  const rendered = key + " = " + tomlEscapeString(value);
  if (keyIndex >= 0) {
    const km = matchKeyLine(lines[keyIndex]);
    const comment = trailingCommentOf(lines[keyIndex], km.matchLength);
    lines[keyIndex] = rendered + comment;
  } else {
    // 新鍵插在標題行之後（緊接標題，保留標題註解）。
    lines.splice(sec.headerIndex + 1, 0, rendered);
  }
  return lines.join("\n");
}

// 以備份區段原文完整還原單一區段（restore 專用）。
// - backupText 為該區段原始完整文字（含標題行）；null 表示原來不存在。
// - 若目前區段不存在而 backupText 存在 → 在檔案末尾補回（不可逆的順序差異僅此情形）。
// - 若 backupText 為 null → 刪除目前區段（含其內容行）。
export function replaceSectionText(content, sectionName, backupText) {
  const lines = content ? content.split("\n") : [];
  const sections = parseSections(lines);
  const sec = sections.find((s) => s.name === sectionName);

  if (backupText === null || backupText === undefined) {
    if (!sec) return content;
    lines.splice(sec.headerIndex, sec.endIndex - sec.headerIndex);
    return lines.join("\n");
  }

  const backupLines = backupText.split("\n");
  const followingHeader = lines.slice(sec ? sec.endIndex : lines.length).some((l) => SECTION_RE.test(l));
  // 尾隨空行：區段後還有其他區段時屬原文一部分須保留；區段在檔尾時僅保留一個換行語意。
  if (!followingHeader) {
    while (backupLines.length > 1 && backupLines[backupLines.length - 1] === "") backupLines.pop();
  }

  if (!sec) {
    let insertAt = lines.length;
    while (insertAt > 0 && lines[insertAt - 1] === "") insertAt--;
    const out = [];
    if (insertAt > 0 && lines[insertAt - 1] !== "") out.push("");
    out.push(...backupLines, "");
    lines.splice(insertAt, lines.length - insertAt, ...out);
    return lines.join("\n");
  }

  lines.splice(sec.headerIndex, sec.endIndex - sec.headerIndex, ...backupLines);
  return lines.join("\n");
}
