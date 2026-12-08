// toml-patch.mjs — 無損局部 TOML 修補（零依賴）
//
// 只定位 [llm] 與 [llm.profiles.scout] / [llm.profiles.verifier] 區段內的鍵值行，
// 其餘所有位元組（註解、空行、其他區段、引號風格）原樣保留。
// 值一律以 TOML 基本字串（雙引號、跳脫）寫出，避免注入。
//
// 掃描原則：逐字元狀態機追蹤多行字串（"""／'''，含跳脫與結尾引號）、單行字串、
// 註解與跨行括號深度。表頭只在「不在多行字串內、括號深度為 0、位於行首邏輯位置」
// 時才被辨識；[[...]] 陣列表同樣是區段邊界。鍵的刪除／取代以完整值跨度為單位，
// 故跨行陣列與多行字串值不會留下孤兒行。引號表頭（如 ["llm"]、[ "llm" ]）以
// 逐段解析點分鍵方式辨識。不支援的合法形式（inline table、受管範圍的點鍵）由
// assertSupportedManagedForms 在寫入前明確拒絕，絕不產生重複定義。

export const MANAGED_SECTIONS = ["llm", "llm.profiles.scout", "llm.profiles.verifier"];

// ---------------------------------------------------------------------------
// 字元掃描狀態機（多行字串／單行字串／註解／括號深度）
// ---------------------------------------------------------------------------

function createScanState() {
  return {
    ml: null, // "basic" | "literal" | null（多行字串）
    single: null, // "basic" | "literal" | null（單行字串，行尾自動重置）
    depth: 0, // [ { 的跨行深度（字串與註解內不計）
    commentIndex: undefined,
    commentDepth: undefined,
    commentMl: undefined,
  };
}

// 由 start 起掃描 text，更新 state。遇到行內註解起點時記錄位置並停止掃描該行。
function scanText(state, text, start = 0) {
  for (let i = start; i < text.length; i++) {
    const ch = text[i];
    if (state.ml === "basic") {
      if (ch === "\\") { i++; continue; }
      if (ch === '"' && text[i + 1] === '"' && text[i + 2] === '"') {
        // 結尾可附帶最多兩個屬於內容的引號，總引號數 3–5。
        let q = 3;
        while (q < 5 && text[i + q] === '"') q++;
        i += q - 1;
        state.ml = null;
      }
      continue;
    }
    if (state.ml === "literal") {
      if (ch === "'" && text[i + 1] === "'" && text[i + 2] === "'") {
        let q = 3;
        while (q < 5 && text[i + q] === "'") q++;
        i += q - 1;
        state.ml = null;
      }
      continue;
    }
    if (state.single) {
      if (state.single === "basic" && ch === "\\") { i++; continue; }
      if (ch === (state.single === "basic" ? '"' : "'")) state.single = null;
      continue;
    }
    if (ch === "#") {
      state.commentIndex = i;
      state.commentDepth = state.depth;
      state.commentMl = state.ml;
      break;
    }
    if (ch === '"') {
      if (text[i + 1] === '"' && text[i + 2] === '"') { state.ml = "basic"; i += 2; continue; }
      state.single = "basic";
      continue;
    }
    if (ch === "'") {
      if (text[i + 1] === "'" && text[i + 2] === "'") { state.ml = "literal"; i += 2; continue; }
      state.single = "literal";
      continue;
    }
    if (ch === "[" || ch === "{") state.depth++;
    else if (ch === "]" || ch === "}") state.depth = Math.max(0, state.depth - 1);
  }
  return state;
}

function scanDocument(lines) {
  const state = createScanState();
  const infos = [];
  for (const line of lines) {
    const atStart = { ml: state.ml, depth: state.depth };
    scanText(state, line, 0);
    state.single = null; // 未閉合的單行字串在行尾重置（原文若合法必已閉合）
    infos.push({ atStart, endMl: state.ml, endDepth: state.depth });
  }
  return infos;
}

// ---------------------------------------------------------------------------
// 點分鍵解析（bare／雙引號／單引號逐段）
// ---------------------------------------------------------------------------

function parseKeySegment(text, i) {
  const ch = text[i];
  if (ch === '"') {
    let j = i + 1;
    let out = "";
    while (j < text.length) {
      const c = text[j];
      if (c === "\\") {
        const n = text[j + 1];
        if (n === undefined) return null;
        if (n === "n") out += "\n";
        else if (n === "t") out += "\t";
        else if (n === "r") out += "\r";
        else if (n === "b") out += "\b";
        else if (n === "f") out += "\f";
        else if (n === "e") out += "\x1b";
        else if (n === "u" || n === "U") {
          const len = n === "u" ? 4 : 8;
          const hex = text.slice(j + 2, j + 2 + len);
          if (!new RegExp("^[0-9a-fA-F]{" + len + "}$").test(hex)) return null;
          out += String.fromCodePoint(parseInt(hex, 16));
          j += 2 + len;
          continue;
        } else out += n; // \" \\ 與其他逃逸字元取其本身
        j += 2;
        continue;
      }
      if (c === '"') return { value: out, end: j + 1 };
      out += c;
      j++;
    }
    return null;
  }
  if (ch === "'") {
    const j = text.indexOf("'", i + 1);
    if (j < 0) return null;
    return { value: text.slice(i + 1, j), end: j + 1 };
  }
  const m = /^[A-Za-z0-9_-]+/.exec(text.slice(i));
  if (!m) return null;
  return { value: m[0], end: i + m[0].length };
}

function skipInlineWs(text, i) {
  while (i < text.length && (text[i] === " " || text[i] === "\t")) i++;
  return i;
}

// 解析完整點分名稱字串（表頭內部或受管區段名），失敗回傳 null。
function parseDottedName(raw) {
  const parts = [];
  let i = skipInlineWs(raw, 0);
  if (i >= raw.length) return null;
  for (;;) {
    const seg = parseKeySegment(raw, i);
    if (!seg) return null;
    parts.push(seg.value);
    i = skipInlineWs(raw, seg.end);
    if (i >= raw.length) break;
    if (raw[i] !== ".") return null;
    i = skipInlineWs(raw, i + 1);
    if (i >= raw.length) return null;
  }
  return parts;
}

// 解析一行表頭；辨識 [name] 與 [[name]]，引號段與點周圍空白皆可，回傳 {parts, isArray} 或 null。
function parseHeaderLine(line) {
  const start = skipInlineWs(line, 0);
  const isArray = line.startsWith("[[", start);
  const openLen = isArray ? 2 : 1;
  if (line[start] !== "[") return null;
  let single = null;
  for (let j = start + openLen; j < line.length; j++) {
    const ch = line[j];
    if (single) {
      if (single === "basic" && ch === "\\") { j++; continue; }
      if (ch === (single === "basic" ? '"' : "'")) single = null;
      continue;
    }
    if (ch === '"') { single = "basic"; continue; }
    if (ch === "'") { single = "literal"; continue; }
    if (isArray) {
      if (ch === "]" && line[j + 1] === "]") {
        const rest = line.slice(j + 2);
        if (!/^\s*(#.*)?$/.test(rest)) return null;
        const parts = parseDottedName(line.slice(start + 2, j));
        return parts ? { parts, isArray: true } : null;
      }
    } else if (ch === "]") {
      const rest = line.slice(j + 1);
      if (!/^\s*(#.*)?$/.test(rest)) return null;
      const parts = parseDottedName(line.slice(start + 1, j));
      return parts ? { parts, isArray: false } : null;
    }
  }
  return null;
}

function parseSections(lines, infos = scanDocument(lines)) {
  // 回傳 [{ name, parts, isArray, headerIndex, endIndex }]；endIndex 為下一表頭索引（不含）。
  const sections = [];
  for (let i = 0; i < lines.length; i++) {
    // 多行字串內或跨行值（陣列／inline table）中間的行不可能是表頭。
    if (infos[i].atStart.ml || infos[i].atStart.depth > 0) continue;
    const h = parseHeaderLine(lines[i]);
    if (h) sections.push({ name: h.parts.join("."), parts: h.parts, isArray: h.isArray, headerIndex: i, endIndex: lines.length });
  }
  for (let i = 0; i < sections.length; i++) {
    sections[i].endIndex = i + 1 < sections.length ? sections[i + 1].headerIndex : lines.length;
  }
  return sections;
}

function partsEqual(a, b) {
  return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((v, idx) => v === b[idx]);
}

function sectionPartsOf(sectionName) {
  return parseDottedName(String(sectionName)) ?? String(sectionName).split(".");
}

function findSection(sections, parts) {
  // 陣列表 [[...]] 是邊界但不是可修補的普通表，略過。
  return sections.find((s) => !s.isArray && partsEqual(s.parts, parts));
}

// ---------------------------------------------------------------------------
// 鍵值行解析與值的完整跨度
// ---------------------------------------------------------------------------

// 鍵值行解析：key 可為點分鍵（各段可帶引號）；回傳 {key, parts, eqIndex, matchLength}。
function matchKeyLine(line) {
  let i = skipInlineWs(line, 0);
  if (i >= line.length) return null;
  const parts = [];
  for (;;) {
    const seg = parseKeySegment(line, i);
    if (!seg) return null;
    parts.push(seg.value);
    i = skipInlineWs(line, seg.end);
    if (line[i] === ".") {
      i = skipInlineWs(line, i + 1);
      if (i >= line.length) return null;
      continue;
    }
    break;
  }
  if (line[i] !== "=") return null;
  return { key: parts.join("."), parts, eqIndex: i, matchLength: i + 1 };
}

// 找鍵值完整跨度的結束行（含）：多行字串未閉合或括號深度 > 0 時繼續延伸。
function findValueEndIndex(lines, keyIndex, eqIndex) {
  const state = createScanState();
  let endIndex = keyIndex;
  for (let idx = keyIndex; idx < lines.length; idx++) {
    scanText(state, lines[idx], idx === keyIndex ? eqIndex + 1 : 0);
    const continued = Boolean(state.ml) || state.depth > 0;
    state.single = null;
    state.commentIndex = undefined;
    endIndex = idx;
    if (!continued) break;
    if (idx === lines.length - 1) endIndex = lines.length - 1;
  }
  return endIndex;
}

// 值結束行上、值完成之後的行尾註解（含其前空白），無則回傳 ""。
function trailingCommentForSpan(lines, keyIndex, eqIndex, endIndex) {
  const state = createScanState();
  for (let idx = keyIndex; idx < endIndex; idx++) {
    scanText(state, lines[idx], idx === keyIndex ? eqIndex + 1 : 0);
    state.single = null;
    state.commentIndex = undefined;
  }
  const endState = { ...state, commentIndex: undefined, commentDepth: undefined, commentMl: undefined };
  const line = lines[endIndex];
  const start = endIndex === keyIndex ? eqIndex + 1 : 0;
  scanText(endState, line, start);
  if (endState.commentIndex === undefined) return "";
  if (endState.commentDepth !== 0 || endState.commentMl) return "";
  let s = endState.commentIndex;
  while (s > start && (line[s - 1] === " " || line[s - 1] === "\t")) s--;
  return line.slice(s);
}

// ---------------------------------------------------------------------------
// 不支援形式偵測（寫入前拒絕）
// ---------------------------------------------------------------------------

function unsupportedError(what) {
  return new Error(
    "Magpie WorkBee bridge: unsupported TOML form in config.toml: " + what +
    ". Rewrite it as a standard table header (for example [llm] or [llm.profiles.scout])" +
    " with plain key/value lines, then retry. Nothing was written.",
  );
}

// 受管範圍內若以 inline table 或點鍵定義了 [llm]／profile 子表，寫入普通表頭會造成
// TOML 重複定義。這類形式在修補前一律明確拒絕（非受管範圍的點鍵不受影響）。
export function assertSupportedManagedForms(content) {
  if (!content) return;
  const lines = content.split("\n");
  const infos = scanDocument(lines);
  let currentParts = [];
  let currentIsArray = false;
  for (let i = 0; i < lines.length; i++) {
    if (infos[i].atStart.ml || infos[i].atStart.depth > 0) continue;
    const header = parseHeaderLine(lines[i]);
    if (header) {
      currentParts = header.parts;
      currentIsArray = header.isArray;
      if (header.isArray && header.parts[0] === "llm") {
        throw unsupportedError("array-of-tables header [[" + header.parts.join(".") + "]] for the managed llm table");
      }
      continue;
    }
    if (currentIsArray) continue;
    const km = matchKeyLine(lines[i]);
    if (!km) continue;
    const isInline = lines[i].slice(km.eqIndex + 1).trimStart().startsWith("{");
    const dotted = km.parts.join(".");
    if (currentParts.length === 0) {
      // 頂層：llm = { ... } 或 llm.<...> = ... 點鍵
      if (km.parts[0] === "llm" && km.parts.length === 1 && isInline) {
        throw unsupportedError('inline table for "llm" at the top level (llm = { ... })');
      }
      if (km.parts[0] === "llm" && km.parts.length > 1) {
        throw unsupportedError('dotted key "' + dotted + '" defining the managed llm table');
      }
    } else if (partsEqual(currentParts, ["llm"])) {
      // [llm] 內：profiles = { ... } 或 profiles.scout[.model] 等點鍵
      if (km.parts[0] === "profiles" && km.parts.length === 1 && isInline) {
        throw unsupportedError('inline table for "llm.profiles" inside [llm] (profiles = { ... })');
      }
      if (km.parts[0] === "profiles" && km.parts.length > 1) {
        throw unsupportedError('dotted key "' + dotted + '" inside [llm] defining a managed profile table');
      }
    } else if (partsEqual(currentParts, ["llm", "profiles"])) {
      // [llm.profiles] 內：scout／verifier 的 inline 或點鍵定義
      if (km.parts[0] === "scout" || km.parts[0] === "verifier") {
        throw unsupportedError('key "' + dotted + '" inside [llm.profiles] defining the managed "' + km.parts[0] + '" profile table');
      }
    }
  }
}

// ---------------------------------------------------------------------------
// 對外修補 API
// ---------------------------------------------------------------------------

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
  // 回傳該區段完整原文（含標題行），不存在回傳 null。[[...]] 陣列表在此截斷區段。
  if (!content) return null;
  const lines = content.split("\n");
  const sec = findSection(parseSections(lines), sectionPartsOf(sectionName));
  if (!sec) return null;
  return lines.slice(sec.headerIndex, sec.endIndex).join("\n");
}

export function getSectionValue(content, sectionName, key) {
  // 回傳該區段內鍵的原始值字串（去除值後註解與前後空白，含跨行值原文）；不存在回傳 null。
  if (!content) return null;
  const lines = content.split("\n");
  const infos = scanDocument(lines);
  const sec = findSection(parseSections(lines, infos), sectionPartsOf(sectionName));
  if (!sec) return null;
  const targetParts = sectionPartsOf(key);
  for (let i = sec.headerIndex + 1; i < sec.endIndex; i++) {
    if (infos[i].atStart.ml || infos[i].atStart.depth > 0) continue;
    const km = matchKeyLine(lines[i]);
    if (km && partsEqual(km.parts, targetParts)) {
      const endIndex = findValueEndIndex(lines, i, km.eqIndex);
      const joined = lines.slice(i, endIndex + 1).join("\n");
      let valuePart = joined.slice(km.eqIndex + 1);
      const comment = trailingCommentForSpan(lines, i, km.eqIndex, endIndex);
      if (comment) valuePart = valuePart.slice(0, valuePart.length - comment.length);
      return valuePart.trim();
    }
  }
  return null;
}

// 在指定區段內設定／移除鍵；區段不存在時依 options.create 建立（插在父區段之後或檔案末尾）。
// options: { create?: boolean, insertAfterSection?: string }
// 值若為跨行值（陣列／多行字串／inline table），移除與取代都以完整跨度處理。
export function setKeyInSection(content, sectionName, key, value, options = {}) {
  const remove = value === null || value === undefined;
  if (content) assertSupportedManagedForms(content);
  const lines = content ? content.split("\n") : [];
  const targetParts = sectionPartsOf(key);
  let sections = parseSections(lines);
  let sec = findSection(sections, sectionPartsOf(sectionName));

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
    sections = parseSections(lines);
    sec = findSection(sections, sectionPartsOf(sectionName));
  }

  // 在區段範圍內找鍵行（只認第一個符合者；多行字串／跨行值中間的行不算鍵）。
  const infos = scanDocument(lines);
  let keyIndex = -1;
  let keyMatch = null;
  let keyEndIndex = -1;
  for (let i = sec.headerIndex + 1; i < sec.endIndex; i++) {
    if (infos[i].atStart.ml || infos[i].atStart.depth > 0) continue;
    const km = matchKeyLine(lines[i]);
    if (km && partsEqual(km.parts, targetParts)) {
      keyIndex = i;
      keyMatch = km;
      keyEndIndex = findValueEndIndex(lines, i, km.eqIndex);
      break;
    }
  }

  if (remove) {
    if (keyIndex >= 0) lines.splice(keyIndex, keyEndIndex - keyIndex + 1);
    return lines.join("\n");
  }

  const rendered = key + " = " + tomlEscapeString(value);
  if (keyIndex >= 0) {
    const comment = trailingCommentForSpan(lines, keyIndex, keyMatch.eqIndex, keyEndIndex);
    lines.splice(keyIndex, keyEndIndex - keyIndex + 1, rendered + comment);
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
  const sec = findSection(sections, sectionPartsOf(sectionName));

  if (backupText === null || backupText === undefined) {
    if (!sec) return content;
    lines.splice(sec.headerIndex, sec.endIndex - sec.headerIndex);
    return lines.join("\n");
  }

  const backupLines = backupText.split("\n");
  const followingHeader = sec ? sections.some((s) => s.headerIndex >= sec.endIndex) : false;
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
