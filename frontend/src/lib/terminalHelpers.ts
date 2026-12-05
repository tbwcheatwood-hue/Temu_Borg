// Pure terminal helpers: ANSI stripping, OSC 133 shell integration parsing,
// compiler/runtime file:line link extraction, workspace path normalization,
// shell command sanitization, and multi-node URL builders.

const ANSI_ESCAPE_RE =
  // eslint-disable-next-line no-control-regex
  /\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b\x9c]*(?:\x07|\x1b\\|\x9c)|[()*+#][0-9A-Za-z]|[=>])/g;

export function stripAnsi(raw: string): string {
  return raw.replace(ANSI_ESCAPE_RE, "");
}

export interface Osc133CommandRecord {
  command: string;
  output: string;
  exitCode: number;
  finishedAt: number;
}

type OscPhase = "idle" | "prompt" | "command" | "output";

const MAX_CAPTURED_OUTPUT = 16 * 1024;
const MAX_CAPTURED_COMMAND = 2048;

export class Osc133Tracker {
  private phase: OscPhase = "idle";
  private pendingTail = "";
  private commandBuf = "";
  private outputBuf = "";
  public lastCompleted: Osc133CommandRecord | null = null;

  reset(): void {
    this.phase = "idle";
    this.pendingTail = "";
    this.commandBuf = "";
    this.outputBuf = "";
    this.lastCompleted = null;
  }

  feed(chunk: string): Osc133CommandRecord[] {
    const completed: Osc133CommandRecord[] = [];
    const input = this.pendingTail + chunk;
    this.pendingTail = "";

    let i = 0;
    while (i < input.length) {
      const escIdx = input.indexOf("\x1b", i);
      if (escIdx === -1) {
        this.appendPlain(input.slice(i));
        break;
      }

      if (escIdx > i) {
        this.appendPlain(input.slice(i, escIdx));
      }

      if (escIdx + 1 >= input.length) {
        this.pendingTail = input.slice(escIdx);
        break;
      }

      const nextCh = input[escIdx + 1];

      if (nextCh === "]") {
        // OSC terminated by BEL (\x07), 7-bit ST (\x1b\\), or 8-bit ST (\x9c)
        const rest = input.slice(escIdx + 2);
        const belIdx = rest.indexOf("\x07");
        const st7Idx = rest.indexOf("\x1b\\");
        const st8Idx = rest.indexOf("\x9c");
        let termRel = -1;
        let termLen = 0;

        for (const [idx, len] of [
          [belIdx, 1],
          [st7Idx, 2],
          [st8Idx, 1],
        ] as const) {
          if (idx !== -1 && (termRel === -1 || idx < termRel)) {
            termRel = idx;
            termLen = len;
          }
        }

        if (termRel === -1) {
          if (input.length - escIdx <= 4096) {
            this.pendingTail = input.slice(escIdx);
            break;
          }
          // Unterminated oversized OSC: skip introducer and continue
          i = escIdx + 2;
          continue;
        }

        const payload = rest.slice(0, termRel);
        const record = this.handleOscPayload(payload);
        if (record) completed.push(record);
        i = escIdx + 2 + termRel + termLen;
        continue;
      }

      if (nextCh === "[") {
        let j = escIdx + 2;
        while (j < input.length) {
          const code = input.charCodeAt(j);
          if (code >= 0x40 && code <= 0x7e) break;
          j += 1;
        }
        if (j >= input.length) {
          if (input.length - escIdx <= 256) {
            this.pendingTail = input.slice(escIdx);
            break;
          }
          i = escIdx + 2;
          continue;
        }
        i = j + 1;
        continue;
      }

      // 3-byte character set / line attribute escapes: ESC ( X, ESC ) X, ESC * X, ESC + X, ESC # X
      if (nextCh === "(" || nextCh === ")" || nextCh === "*" || nextCh === "+" || nextCh === "#") {
        if (escIdx + 2 >= input.length) {
          this.pendingTail = input.slice(escIdx);
          break;
        }
        i = escIdx + 3;
        continue;
      }

      // Two-char escape sequence
      i = escIdx + 2;
    }

    return completed;
  }

  private handleOscPayload(payload: string): Osc133CommandRecord | null {
    if (!payload.startsWith("133;")) {
      return null;
    }
    const body = payload.slice(4);
    const semi = body.indexOf(";");
    const marker = semi === -1 ? body : body.slice(0, semi);
    const param = semi === -1 ? "" : body.slice(semi + 1);

    if (marker === "A") {
      this.phase = "prompt";
      return null;
    }
    if (marker === "B") {
      this.phase = "command";
      this.commandBuf = "";
      return null;
    }
    if (marker === "E") {
      if (param) {
        this.commandBuf = param.slice(0, MAX_CAPTURED_COMMAND);
      }
      return null;
    }
    if (marker === "C") {
      this.phase = "output";
      this.outputBuf = "";
      return null;
    }
    if (marker === "D") {
      const codeStr = param.split(";")[0]?.trim() ?? "";
      const parsed = codeStr === "" ? 0 : Number.parseInt(codeStr, 10);
      const exitCode = Number.isFinite(parsed) ? parsed : 0;
      const command = cleanCapturedText(this.commandBuf);
      const output = cleanCapturedText(this.outputBuf);
      const record: Osc133CommandRecord = {
        command,
        output,
        exitCode,
        finishedAt: Date.now(),
      };
      this.lastCompleted = record;
      this.phase = "idle";
      return record;
    }
    return null;
  }

  private appendPlain(raw: string): void {
    const clean = stripAnsi(raw);
    if (!clean) return;
    if (this.phase === "command") {
      this.commandBuf = (this.commandBuf + clean).slice(-MAX_CAPTURED_COMMAND);
    } else if (this.phase === "output") {
      this.outputBuf = (this.outputBuf + clean).slice(-MAX_CAPTURED_OUTPUT);
    }
  }
}

function cleanCapturedText(raw: string): string {
  let out = "";
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === "\b" || ch === "\x7f") {
      out = out.slice(0, -1);
    } else if (ch === "\r") {
      if (raw[i + 1] === "\n") {
        out += "\n";
        i += 1;
      } else {
        // Bare CR overwrites current line back to the previous newline (progress bars)
        const lastNl = out.lastIndexOf("\n");
        out = lastNl === -1 ? "" : out.slice(0, lastNl + 1);
      }
    } else {
      out += ch;
    }
  }
  return out.trim();
}

export interface FileLinkMatch {
  raw: string;
  path: string;
  line: number;
  column?: number;
  startIndex: number;
  endIndex: number;
}

const FILE_EXT_GROUP =
  "(?:rs|ts|tsx|js|jsx|mjs|cjs|py|go|toml|json|ya?ml|md|css|scss|html|sql|sh|ps1|c|cc|cpp|h|hpp|java|kt|rb|php|swift|txt|lock)";

const FILE_COLON_RE = new RegExp(
  `(^|[\\s(\"'\\[\\{>])((?:[A-Za-z]:[\\\\/]|\\.{0,2}[\\\\/])?[A-Za-z0-9_.\\-/\\\\]+\\.${FILE_EXT_GROUP}):(\\d+)(?::(\\d+))?`,
  "gi",
);

const FILE_PARENS_RE = new RegExp(
  `(^|[\\s\"'\\[])((?:[A-Za-z]:[\\\\/]|\\.{0,2}[\\\\/])?[A-Za-z0-9_.\\-/\\\\]+\\.${FILE_EXT_GROUP})\\((\\d+)(?:,(\\d+))?\\)`,
  "gi",
);

const PYTHON_TRACE_RE = /File "([^"]+\.[A-Za-z0-9]+)", line (\d+)/g;

function isInsideUrlToken(lineText: string, startIndex: number): boolean {
  let tokenStart = startIndex;
  while (tokenStart > 0 && !/[\s"'<>()[\]{}]/.test(lineText[tokenStart - 1])) {
    tokenStart -= 1;
  }
  let tokenEnd = startIndex;
  while (tokenEnd < lineText.length && !/[\s"'<>()[\]{}]/.test(lineText[tokenEnd])) {
    tokenEnd += 1;
  }
  const token = lineText.slice(tokenStart, tokenEnd);
  return /^(?:https?|wss?|ftp|file):\/\//i.test(token);
}

export function parseFileLinks(lineText: string): FileLinkMatch[] {
  const matches: FileLinkMatch[] = [];
  const seenRanges = new Set<string>();

  const pushMatch = (
    raw: string,
    path: string,
    lineStr: string,
    colStr: string | undefined,
    startIndex: number,
  ) => {
    const line = Number.parseInt(lineStr, 10);
    if (!Number.isFinite(line) || line <= 0) return;
    if (isInsideUrlToken(lineText, startIndex) || /^[a-z]+:\/\//i.test(raw)) return;
    const column = colStr ? Number.parseInt(colStr, 10) : undefined;
    const endIndex = startIndex + raw.length;
    const key = `${startIndex}:${endIndex}`;
    if (seenRanges.has(key)) return;
    seenRanges.add(key);
    matches.push({
      raw,
      path,
      line,
      ...(column && Number.isFinite(column) && column > 0 ? { column } : {}),
      startIndex,
      endIndex,
    });
  };

  for (const m of lineText.matchAll(FILE_COLON_RE)) {
    const lead = m[1] ?? "";
    const path = m[2];
    const lineStr = m[3];
    const colStr = m[4];
    const raw = colStr ? `${path}:${lineStr}:${colStr}` : `${path}:${lineStr}`;
    const startIndex = (m.index ?? 0) + lead.length;
    pushMatch(raw, path, lineStr, colStr, startIndex);
  }

  for (const m of lineText.matchAll(FILE_PARENS_RE)) {
    const lead = m[1] ?? "";
    const path = m[2];
    const lineStr = m[3];
    const colStr = m[4];
    const raw = colStr ? `${path}(${lineStr},${colStr})` : `${path}(${lineStr})`;
    const startIndex = (m.index ?? 0) + lead.length;
    pushMatch(raw, path, lineStr, colStr, startIndex);
  }

  for (const m of lineText.matchAll(PYTHON_TRACE_RE)) {
    const full = m[0];
    const path = m[1];
    const lineStr = m[2];
    const startIndex = m.index ?? 0;
    pushMatch(full, path, lineStr, undefined, startIndex);
  }

  matches.sort((a, b) => a.startIndex - b.startIndex);
  return matches;
}

export function normalizeWorkspacePath(rawPath: string, workspaceFiles: string[]): string {
  const cleaned = rawPath
    .replace(/\\/g, "/")
    .replace(/^[A-Za-z]:\//, "/")
    .replace(/^\.\//, "")
    .replace(/^\/work\//, "");
  if (workspaceFiles.length === 0) return cleaned;
  if (workspaceFiles.includes(cleaned)) return cleaned;

  const trimmedLead = cleaned.replace(/^\/+/, "");
  if (workspaceFiles.includes(trimmedLead)) return trimmedLead;

  let best: string | null = null;
  for (const candidate of workspaceFiles) {
    if (cleaned.endsWith(`/${candidate}`) || candidate.endsWith(`/${trimmedLead}`)) {
      if (!best || candidate.length > best.length) {
        best = candidate;
      }
    }
  }
  return best ?? cleaned;
}

export function extractShellCommand(raw: string): string {
  let text = raw.trim();
  const fenceMatch = text.match(/```[a-zA-Z0-9_-]*\s*\n?([\s\S]*?)```/);
  if (fenceMatch && fenceMatch[1]) {
    text = fenceMatch[1].trim();
  }
  const lines = text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.length > 0 && !l.startsWith("#"));
  if (lines.length === 0) return "";
  let cmd = lines[0];
  if (cmd.startsWith("`") && cmd.endsWith("`") && cmd.length >= 2) {
    cmd = cmd.slice(1, -1).trim();
  }
  cmd = cmd.replace(/^(?:\$\s+|PS>\s+)/i, "");
  // Strip all carriage returns, newlines, and ASCII control characters so commands never auto-execute
  // eslint-disable-next-line no-control-regex
  return cmd.replace(/[\x00-\x1f\x7f]/g, "").trim();
}

export interface TerminalNodeTarget {
  nodeId: string;
  name: string;
  hostname: string;
  os: string;
  address: string;
  apiPort: number;
  isLocal: boolean;
  online: boolean;
  roles: string[];
}

function isRawIpAddress(host: string): boolean {
  const clean = host.replace(/^\[|\]$/g, "").trim();
  if (/^\d{1,3}(?:\.\d{1,3}){3}$/.test(clean)) return true;
  return clean.includes(":");
}

function remoteSchemeForHost(host: string, originHttps: boolean): "http" | "https" {
  if (isRawIpAddress(host)) return "http";
  if (host.toLowerCase().endsWith(".ts.net") && originHttps) return "https";
  return originHttps ? "https" : "http";
}

function formatHostForUrl(address: string): string {
  const trimmed = address.trim();
  if (trimmed.includes(":") && !trimmed.startsWith("[")) {
    return `[${trimmed}]`;
  }
  return trimmed;
}

export function buildNodeHttpBase(
  target: TerminalNodeTarget | null | undefined,
  apiBase = "",
  currentOrigin?: string,
): string {
  if (!target || target.isLocal || !target.address) {
    return apiBase;
  }
  const origin =
    currentOrigin ??
    (typeof location !== "undefined" ? location.origin : "http://127.0.0.1:8080");
  const scheme = remoteSchemeForHost(target.address, origin.startsWith("https://"));
  const host = formatHostForUrl(target.address);
  const port = target.apiPort || 8080;
  return `${scheme}://${host}:${port}`;
}

export function buildNodeTerminalWsUrl(
  target: TerminalNodeTarget | null | undefined,
  opts: {
    sessionId?: string | null;
    lastSeq?: number;
    cols?: number;
    rows?: number;
    apiBase?: string;
    currentOrigin?: string;
  } = {},
): string {
  const origin =
    opts.currentOrigin ??
    (typeof location !== "undefined" ? location.origin : "http://127.0.0.1:8080");
  const originHttps = origin.startsWith("https://");

  let wsBase: string;
  if (target && !target.isLocal && target.address) {
    const httpScheme = remoteSchemeForHost(target.address, originHttps);
    const wsScheme = httpScheme === "https" ? "wss" : "ws";
    const host = formatHostForUrl(target.address);
    const port = target.apiPort || 8080;
    wsBase = `${wsScheme}://${host}:${port}`;
  } else if (opts.apiBase) {
    const u = new URL(opts.apiBase, origin);
    wsBase = `${u.protocol === "https:" ? "wss" : "ws"}://${u.host}`;
  } else {
    const u = new URL(origin);
    wsBase = `${u.protocol === "https:" ? "wss" : "ws"}://${u.host}`;
  }

  const params = new URLSearchParams();
  if (opts.sessionId) params.set("session_id", opts.sessionId);
  if (opts.lastSeq && opts.lastSeq > 0) params.set("last_seq", String(opts.lastSeq));
  if (opts.cols && opts.cols > 0) params.set("cols", String(opts.cols));
  if (opts.rows && opts.rows > 0) params.set("rows", String(opts.rows));
  const qs = params.toString();
  return `${wsBase}/api/terminal/ws${qs ? `?${qs}` : ""}`;
}
