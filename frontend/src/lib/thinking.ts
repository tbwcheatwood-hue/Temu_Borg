export interface ThinkingSegment {
  type: "think" | "text";
  content: string;
  closed: boolean;
}

export interface ParsedThinking {
  segments: ThinkingSegment[];
  hasOpenThink: boolean;
}

const OPEN_TAG = /<think>/i;
const TAG_RE = /<\/?think>/gi;

/**
 * Parse `<think>...</think>` blocks safely across streaming chunks, nested tags,
 * unclosed blocks, and stray closing tags without ever dropping response content.
 */
export function parseThinking(raw: string): ParsedThinking {
  if (!raw || !OPEN_TAG.test(raw)) {
    // Handle stray closing tags cleanly without losing text before/after
    const cleaned = raw.replace(/<\/think>/gi, "");
    return {
      segments: cleaned ? [{ type: "text", content: cleaned, closed: true }] : [],
      hasOpenThink: false,
    };
  }

  const segments: ThinkingSegment[] = [];
  let depth = 0;
  let cursor = 0;
  let blockStart = 0;

  TAG_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = TAG_RE.exec(raw)) !== null) {
    const tag = match[0].toLowerCase();
    const index = match.index;

    if (tag === "<think>") {
      if (depth === 0) {
        const before = raw.slice(cursor, index);
        if (before) {
          segments.push({ type: "text", content: before, closed: true });
        }
        blockStart = index + match[0].length;
      }
      depth += 1;
      cursor = index + match[0].length;
    } else {
      // </think>
      if (depth > 0) {
        depth -= 1;
        if (depth === 0) {
          const inner = raw.slice(blockStart, index);
          segments.push({ type: "think", content: inner, closed: true });
          cursor = index + match[0].length;
        }
      } else {
        // Stray closing tag outside <think>: preserve preceding text and skip the stray tag
        const before = raw.slice(cursor, index);
        if (before) {
          segments.push({ type: "text", content: before, closed: true });
        }
        cursor = index + match[0].length;
      }
    }
  }

  let hasOpenThink = false;
  if (depth > 0) {
    hasOpenThink = true;
    const inner = raw.slice(blockStart);
    segments.push({ type: "think", content: inner, closed: false });
  } else if (cursor < raw.length) {
    const tail = raw.slice(cursor);
    if (tail) {
      segments.push({ type: "text", content: tail, closed: true });
    }
  }

  return { segments, hasOpenThink };
}
