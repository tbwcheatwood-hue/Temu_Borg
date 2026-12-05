import { fsList, fsRead, type ContextAttachmentSummary } from "./api";
import type {
  EditorSelection,
  OpenFile,
  TerminalContextSnapshot,
  WorkspaceFileEntry,
} from "./store";

export type ContextKind = "file" | "active" | "selection" | "terminal" | "folder";
export type { ContextAttachmentSummary };

export interface FileContextAttachment {
  id: string;
  kind: "file" | "active";
  path: string;
  name: string;
}

export interface SelectionContextAttachment {
  id: string;
  kind: "selection";
  path: string;
  name: string;
  startLine: number;
  endLine: number;
  language: string;
  text: string;
}

export interface FolderContextAttachment {
  id: string;
  kind: "folder";
  path: string;
  name: string;
}

export interface TerminalContextAttachment {
  id: string;
  kind: "terminal";
  sessionId: string;
  sessionName: string;
  lines: string[];
  status: string;
  exitCode?: number | null;
  updatedAt: number;
}

export type ContextAttachment =
  | FileContextAttachment
  | FolderContextAttachment
  | SelectionContextAttachment
  | TerminalContextAttachment;

export interface BuiltContextPayload {
  contextBlock: string;
  summaries: ContextAttachmentSummary[];
  warnings: string[];
}

const PER_ITEM_MAX_CHARS = 16_000;
const TOTAL_MAX_CHARS = 48_000;

function truncateDeterministic(text: string, limit: number): { text: string; truncated: boolean } {
  if (text.length <= limit) {
    return { text, truncated: false };
  }
  const safeLimit = Math.max(0, limit);
  const dropped = text.length - safeLimit;
  return {
    text: `${text.slice(0, safeLimit)}\n... [truncated ${dropped} chars]`,
    truncated: true,
  };
}

function escapeAttr(value: string): string {
  return value.replace(/&/g, "&amp;").replace(/"/g, "&quot;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

function fuzzyScore(candidate: string, query: string): number | null {
  if (!query) return 0;
  const hay = candidate.toLowerCase();
  const needle = query.toLowerCase();
  const idx = hay.indexOf(needle);
  if (idx !== -1) {
    const base = hay.split("/").pop() || hay;
    if (base.startsWith(needle)) return 1000 - hay.length;
    if (base.includes(needle)) return 700 - hay.length;
    return 400 - idx - hay.length * 0.1;
  }
  let qi = 0;
  let score = 0;
  let lastMatch = -1;
  for (let i = 0; i < hay.length && qi < needle.length; i += 1) {
    if (hay[i] === needle[qi]) {
      score += lastMatch === i - 1 ? 15 : 5;
      lastMatch = i;
      qi += 1;
    }
  }
  return qi === needle.length ? score - hay.length * 0.2 : null;
}

export function fuzzyMatchFiles(
  files: WorkspaceFileEntry[],
  query: string,
  limit = 12,
): WorkspaceFileEntry[] {
  const trimmed = query.trim();
  if (!trimmed) {
    return files.slice(0, limit);
  }
  const scored: Array<{ file: WorkspaceFileEntry; score: number }> = [];
  for (const file of files) {
    const s = fuzzyScore(file.path, trimmed);
    if (s !== null) {
      scored.push({ file, score: s });
    }
  }
  scored.sort((a, b) => b.score - a.score || a.file.path.localeCompare(b.file.path));
  return scored.slice(0, limit).map((item) => item.file);
}

export async function buildContextPayload(
  attachments: ContextAttachment[],
  openFiles: OpenFile[],
  activeSelection: EditorSelection | null,
  terminalSnapshot: TerminalContextSnapshot | null,
  maxTotalChars = TOTAL_MAX_CHARS,
): Promise<BuiltContextPayload> {
  if (attachments.length === 0) {
    return { contextBlock: "", summaries: [], warnings: [] };
  }

  let remaining = maxTotalChars;
  const blocks: string[] = [];
  const summaries: ContextAttachmentSummary[] = [];
  const warnings: string[] = [];

  for (const att of attachments) {
    const itemLimit = Math.min(PER_ITEM_MAX_CHARS, Math.max(256, remaining));
    if (att.kind === "file" || att.kind === "active") {
      const open = openFiles.find((f) => f.path === att.path);
      let raw = "";
      let dirty = false;
      let errMsg: string | undefined;
      let language = open?.language || "";

      if (open && open.loaded) {
        raw = open.content;
        dirty = open.dirty;
      } else {
        try {
          const read = await fsRead(att.path);
          raw = read.content;
        } catch (e) {
          errMsg = e instanceof Error ? e.message : String(e);
        }
      }

      if (errMsg) {
        warnings.push(`Could not read ${att.path}: ${errMsg}`);
        blocks.push(
          `<file path="${escapeAttr(att.path)}" status="unavailable">${escapeAttr(errMsg)}</file>`,
        );
        summaries.push({
          kind: att.kind,
          label: att.name,
          path: att.path,
          error: errMsg,
          charCount: 0,
        });
        continue;
      }

      const { text, truncated } = truncateDeterministic(raw, itemLimit);
      remaining = Math.max(0, remaining - text.length);
      if (truncated) warnings.push(`Truncated ${att.path} to fit context limit.`);
      const attrs = [
        `path="${escapeAttr(att.path)}"`,
        language ? `language="${escapeAttr(language)}"` : "",
        dirty ? `dirty="true"` : "",
        truncated ? `truncated="true"` : "",
      ]
        .filter(Boolean)
        .join(" ");
      blocks.push(`<file ${attrs}>\n${text}\n</file>`);
      summaries.push({
        kind: att.kind,
        label: att.name,
        path: att.path,
        dirty,
        truncated,
        charCount: text.length,
      });
    } else if (att.kind === "folder") {
      try {
        const listed = await fsList(att.path || ".");
        const raw = listed.entries.map((entry) => `${entry.type}\t${entry.name}`).join("\n");
        const { text, truncated } = truncateDeterministic(raw, itemLimit);
        remaining = Math.max(0, remaining - text.length);
        blocks.push(`<folder path="${escapeAttr(att.path)}"${truncated ? ' truncated="true"' : ""}>\n${text}\n</folder>`);
        summaries.push({ kind: "folder", label: att.name, path: att.path, truncated, charCount: text.length });
      } catch (err) {
        const message = err instanceof Error ? err.message : String(err);
        warnings.push(`Could not list ${att.path}: ${message}`);
        blocks.push(`<folder path="${escapeAttr(att.path)}" status="unavailable">${escapeAttr(message)}</folder>`);
        summaries.push({ kind: "folder", label: att.name, path: att.path, error: message, charCount: 0 });
      }
    } else if (att.kind === "selection") {
      const current =
        activeSelection && activeSelection.filePath === att.path && activeSelection.hasSelection
          ? activeSelection
          : null;
      const selText = current?.text ?? att.text;
      const startLine = current?.startLine ?? att.startLine;
      const endLine = current?.endLine ?? att.endLine;
      const lineRange = `L${startLine}-L${endLine}`;

      if (!selText) {
        const msg = "Selection is empty or was cleared.";
        warnings.push(`${att.path} (${lineRange}): ${msg}`);
        blocks.push(
          `<selection path="${escapeAttr(att.path)}" lines="${lineRange}" status="empty">${msg}</selection>`,
        );
        summaries.push({
          kind: "selection",
          label: `${att.name}:${lineRange}`,
          path: att.path,
          lineRange,
          error: msg,
          charCount: 0,
        });
        continue;
      }

      const { text, truncated } = truncateDeterministic(selText, itemLimit);
      remaining = Math.max(0, remaining - text.length);
      if (truncated) warnings.push(`Truncated selection in ${att.path} (${lineRange}).`);
      blocks.push(
        `<selection path="${escapeAttr(att.path)}" lines="${lineRange}"${att.language ? ` language="${escapeAttr(att.language)}"` : ""}${truncated ? ' truncated="true"' : ""}>\n${text}\n</selection>`,
      );
      summaries.push({
        kind: "selection",
        label: `${att.name}:${lineRange}`,
        path: att.path,
        lineRange,
        truncated,
        charCount: text.length,
      });
    } else if (att.kind === "terminal") {
      const live =
        terminalSnapshot && terminalSnapshot.sessionId === att.sessionId ? terminalSnapshot : null;
      const lines = (live?.lines ?? att.lines).slice(-50);
      const status = live?.status ?? att.status;
      const exitCode = live?.exitCode ?? att.exitCode;
      const updatedAt = live?.updatedAt ?? att.updatedAt;
      const joined = lines.join("\n").trimEnd();
      const stale = status === "disconnected" || Date.now() - updatedAt > 120_000;

      if (!joined) {
        const msg = `Terminal (${att.sessionName}, ${status}) has no output yet.`;
        warnings.push(msg);
        blocks.push(
          `<terminal session="${escapeAttr(att.sessionName)}" status="${escapeAttr(status)}">${msg}</terminal>`,
        );
        summaries.push({
          kind: "terminal",
          label: att.sessionName,
          error: "empty",
          charCount: 0,
        });
        continue;
      }

      const { text, truncated } = truncateDeterministic(joined, itemLimit);
      remaining = Math.max(0, remaining - text.length);
      const attrs = [
        `session="${escapeAttr(att.sessionName)}"`,
        `status="${escapeAttr(status)}"`,
        exitCode != null ? `exit_code="${exitCode}"` : "",
        stale ? `stale="true"` : "",
        truncated ? `truncated="true"` : "",
      ]
        .filter(Boolean)
        .join(" ");
      blocks.push(`<terminal ${attrs}>\n${text}\n</terminal>`);
      summaries.push({
        kind: "terminal",
        label: att.sessionName,
        truncated,
        charCount: text.length,
      });
    }
  }

  const contextBlock = `<ide_context>\n${blocks.join("\n")}\n</ide_context>`;
  return { contextBlock, summaries, warnings };
}
