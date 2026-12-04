import type { ChatMessage } from "./api";
import type { ContextAttachment } from "./context";
import type { EditorSelection, OpenFile, TerminalContextSnapshot } from "./store";

/**
 * Deterministic prompt-token estimate (~4 chars/token + message framing).
 * Always presented in the UI as an estimate unless an exact server token
 * count is reported.
 */
export function estimateTokens(text: string): number {
  if (!text) return 0;
  return Math.max(1, Math.ceil(text.length / 4));
}

export function estimateMessagesTokens(messages: ChatMessage[]): number {
  let total = 0;
  for (const msg of messages) {
    total += 4; // role/message framing overhead
    total += estimateTokens(msg.content);
  }
  return total;
}

export function estimateAttachmentsTokens(
  attachments: ContextAttachment[],
  openFiles: OpenFile[],
  selection: EditorSelection | null,
  terminal: TerminalContextSnapshot | null,
): number {
  let total = 0;
  for (const att of attachments) {
    if (att.kind === "file" || att.kind === "active") {
      const open = openFiles.find((f) => f.path === att.path);
      if (open?.loaded) {
        total += Math.min(4000, estimateTokens(open.content)) + 12;
      } else {
        total += 64; // file not yet cached in memory
      }
    } else if (att.kind === "selection") {
      const text =
        selection && selection.filePath === att.path && selection.hasSelection
          ? selection.text
          : att.text;
      total += Math.min(4000, estimateTokens(text)) + 12;
    } else if (att.kind === "terminal") {
      const live =
        terminal && terminal.sessionId === att.sessionId ? terminal.lines : att.lines;
      total += Math.min(4000, estimateTokens(live.join("\n"))) + 12;
    }
  }
  return total;
}
