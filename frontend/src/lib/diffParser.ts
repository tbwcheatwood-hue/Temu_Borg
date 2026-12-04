import { parseThinking } from "./thinking";

export interface DetectedFileChange {
  id: string;
  path: string;
  mode: "unified_diff" | "search_replace" | "full_replace";
  diff?: string;
  search?: string;
  replace?: string;
  content?: string;
  language?: string;
  addedLines: number;
  removedLines: number;
  createIfMissing: boolean;
}

function cleanDiffPath(raw: string): string {
  let p = raw.trim().replace(/^["']|["']$/g, "");
  p = p.split("\t")[0].trim();
  if (p === "/dev/null") return "";
  if (p.startsWith("a/") || p.startsWith("b/")) {
    p = p.slice(2);
  }
  return p.replace(/^\.\//, "");
}

function countUnifiedDiffStats(diff: string): { added: number; removed: number } {
  let added = 0;
  let removed = 0;
  for (const line of diff.split("\n")) {
    if (line.startsWith("+++") || line.startsWith("---")) continue;
    if (line.startsWith("+")) added += 1;
    else if (line.startsWith("-")) removed += 1;
  }
  return { added, removed };
}

function extractFenceTargetPath(info: string): { lang: string; path: string | null } {
  const tokens = info.trim().split(/\s+/).filter(Boolean);
  const lang = tokens[0] || "";
  for (const tok of tokens.slice(1)) {
    const m = /^(?:file|path)=["']?([^"'\s]+)["']?$/i.exec(tok);
    if (m) {
      return { lang, path: m[1].replace(/^\.\//, "") };
    }
  }
  return { lang, path: null };
}

function extractPrecedingPath(lines: string[], beforeLineIdx: number): string | null {
  for (let i = beforeLineIdx - 1; i >= Math.max(0, beforeLineIdx - 3); i -= 1) {
    const line = lines[i].trim();
    if (!line) continue;
    const fileLabel = /^(?:[-*#>\s]*)?(?:file|path)\s*:\s*`?([^\s`]+)`?/i.exec(line);
    if (fileLabel) return cleanDiffPath(fileLabel[1]);
    const backtickOnly = /^(?:[-*#>\s]*)?`([A-Za-z0-9_./\\-]+\.[A-Za-z0-9]+)`\s*:?\s*$/.exec(line);
    if (backtickOnly) return cleanDiffPath(backtickOnly[1]);
  }
  return null;
}

function splitMultiFileUnifiedDiff(rawDiff: string, fallbackPath: string | null): DetectedFileChange[] {
  const lines = rawDiff.split("\n");
  const sections: Array<{ path: string; createIfMissing: boolean; lines: string[] }> = [];
  let currentPath = fallbackPath || "";
  let currentCreate = false;
  let buf: string[] = [];

  const flush = () => {
    const text = buf.join("\n").trim();
    if (text && /@@\s*-\d+/.test(text) && currentPath) {
      sections.push({
        path: currentPath,
        createIfMissing: currentCreate,
        lines: [...buf],
      });
    }
    buf = [];
  };

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    if (line.startsWith("diff --git ")) {
      flush();
      const parts = line.split(/\s+/);
      const bPath = parts[3] ? cleanDiffPath(parts[3]) : "";
      currentPath = bPath || fallbackPath || "";
      currentCreate = false;
      buf.push(line);
      continue;
    }
    if (line.startsWith("--- ") && i + 1 < lines.length && lines[i + 1].startsWith("+++ ")) {
      const hasHunkSoFar = buf.some((l) => l.startsWith("@@"));
      if (hasHunkSoFar) {
        flush();
      }
      const oldRaw = line.slice(4).trim();
      const newRaw = lines[i + 1].slice(4).trim();
      currentCreate = oldRaw === "/dev/null";
      const parsedNew = cleanDiffPath(newRaw);
      const parsedOld = cleanDiffPath(oldRaw);
      currentPath = parsedNew || parsedOld || fallbackPath || "";
      buf.push(line, lines[i + 1]);
      i += 1;
      continue;
    }
    buf.push(line);
  }
  flush();

  return sections.map((sec, idx) => {
    const diffText = `${sec.lines.join("\n")}\n`;
    const stats = countUnifiedDiffStats(diffText);
    return {
      id: `diff-${idx}-${sec.path}`,
      path: sec.path,
      mode: "unified_diff",
      diff: diffText,
      language: "diff",
      addedLines: stats.added,
      removedLines: stats.removed,
      createIfMissing: sec.createIfMissing,
    };
  });
}

function parseSearchReplaceBlocks(body: string, path: string, baseIdx: number): DetectedFileChange[] {
  const out: DetectedFileChange[] = [];
  const re = /<<<<<<<\s*SEARCH[^\n]*\n([\s\S]*?)\n=======\n([\s\S]*?)\n>>>>>>>\s*REPLACE/g;
  let match: RegExpExecArray | null;
  let sub = 0;
  while ((match = re.exec(body)) !== null) {
    const search = match[1];
    const replace = match[2];
    if (!search) continue;
    out.push({
      id: `sr-${baseIdx}-${sub}-${path}`,
      path,
      mode: "search_replace",
      search,
      replace,
      addedLines: replace ? replace.split("\n").length : 0,
      removedLines: search ? search.split("\n").length : 0,
      createIfMissing: false,
    });
    sub += 1;
  }
  return out;
}

/**
 * Extract explicit structured file modifications from completed assistant markdown.
 * Plain code blocks without explicit diff/file-edit metadata are ignored.
 */
export function parseDetectedChanges(markdown: string): DetectedFileChange[] {
  if (!markdown.trim()) return [];
  const visible = parseThinking(markdown)
    .segments.filter((s) => s.type === "text")
    .map((s) => s.content)
    .join("\n");

  const changes: DetectedFileChange[] = [];
  const lines = visible.split("\n");
  let idx = 0;
  let seq = 0;

  while (idx < lines.length) {
    const line = lines[idx];
    const fenceOpen = /^```([^\n]*)$/.exec(line.trim());
    if (fenceOpen) {
      const info = fenceOpen[1];
      const { lang, path: fencePath } = extractFenceTargetPath(info);
      const startLine = idx;
      idx += 1;
      const bodyLines: string[] = [];
      while (idx < lines.length && !/^```\s*$/.test(lines[idx].trim())) {
        bodyLines.push(lines[idx]);
        idx += 1;
      }
      const body = bodyLines.join("\n");
      const targetPath = fencePath || extractPrecedingPath(lines, startLine);

      if ((lang === "diff" || lang === "patch") && /@@\s*-\d+/.test(body)) {
        const parsedDiffs = splitMultiFileUnifiedDiff(body, targetPath);
        for (const item of parsedDiffs) {
          changes.push({ ...item, id: `chg-${seq++}-${item.path}` });
        }
      } else if (/<<<<<<<\s*SEARCH/.test(body) && targetPath) {
        const srBlocks = parseSearchReplaceBlocks(body, targetPath, seq);
        for (const item of srBlocks) {
          changes.push({ ...item, id: `chg-${seq++}-${item.path}` });
        }
      } else if (fencePath) {
        const lineCount = body ? body.split("\n").length : 0;
        changes.push({
          id: `chg-${seq++}-${fencePath}`,
          path: fencePath,
          mode: "full_replace",
          content: body.endsWith("\n") ? body : `${body}\n`,
          language: lang || undefined,
          addedLines: lineCount,
          removedLines: 0,
          createIfMissing: true,
        });
      }
      idx += 1;
      continue;
    }
    idx += 1;
  }

  // Also detect <file_edit path="...">...</file_edit> blocks outside fences
  const xmlRe = /<file_edit\s+path=["']([^"']+)["']\s*>([\s\S]*?)<\/file_edit>/gi;
  let xmlMatch: RegExpExecArray | null;
  while ((xmlMatch = xmlRe.exec(visible)) !== null) {
    const targetPath = cleanDiffPath(xmlMatch[1]);
    const body = xmlMatch[2].replace(/^\n/, "");
    if (!targetPath) continue;
    if (/<<<<<<<\s*SEARCH/.test(body)) {
      for (const item of parseSearchReplaceBlocks(body, targetPath, seq)) {
        changes.push({ ...item, id: `chg-${seq++}-${item.path}` });
      }
    } else {
      changes.push({
        id: `chg-${seq++}-${targetPath}`,
        path: targetPath,
        mode: "full_replace",
        content: body,
        addedLines: body ? body.split("\n").length : 0,
        removedLines: 0,
        createIfMissing: true,
      });
    }
  }

  return changes;
}
