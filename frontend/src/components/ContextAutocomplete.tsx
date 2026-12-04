import { useEffect, useMemo, useState } from "react";
import { fuzzyMatchFiles } from "../lib/context";
import type {
  EditorSelection,
  OpenFile,
  TerminalContextSnapshot,
  WorkspaceFileEntry,
} from "../lib/store";

export type AutocompleteAction =
  | { kind: "category"; mode: "file"; label: string; description: string }
  | { kind: "active"; label: string; description: string; disabled?: boolean }
  | { kind: "selection"; label: string; description: string; disabled?: boolean }
  | { kind: "terminal"; label: string; description: string; disabled?: boolean }
  | { kind: "file"; path: string; name: string };

interface ContextAutocompleteProps {
  query: string;
  workspaceFiles: WorkspaceFileEntry[];
  activeFile: OpenFile | null;
  editorSelection: EditorSelection | null;
  terminalSnapshot: TerminalContextSnapshot | null;
  onSelect: (item: AutocompleteAction) => void;
  onDismiss: () => void;
}

export function ContextAutocomplete({
  query,
  workspaceFiles,
  activeFile,
  editorSelection,
  terminalSnapshot,
  onSelect,
  onDismiss,
}: ContextAutocompleteProps) {
  const [selectedIndex, setSelectedIndex] = useState(0);

  const items = useMemo<AutocompleteAction[]>(() => {
    const q = query.trim();
    const lower = q.toLowerCase();

    // Explicit `@file <subquery>` or direct file search
    if (lower.startsWith("file:") || lower.startsWith("file ")) {
      const sub = q.slice(5).trim();
      return fuzzyMatchFiles(workspaceFiles, sub, 12).map((f) => ({
        kind: "file",
        path: f.path,
        name: f.name,
      }));
    }

    const specials: Array<Exclude<AutocompleteAction, { kind: "file" }>> = [
      {
        kind: "active",
        label: "@active",
        description: activeFile
          ? `${activeFile.path}${activeFile.dirty ? " (unsaved)" : ""}`
          : "No active file open",
        disabled: !activeFile,
      },
      {
        kind: "selection",
        label: "@selection",
        description: editorSelection?.hasSelection
          ? `${editorSelection.fileName} L${editorSelection.startLine}-L${editorSelection.endLine}`
          : "No active editor selection",
        disabled: !editorSelection?.hasSelection,
      },
      {
        kind: "terminal",
        label: "@terminal",
        description: terminalSnapshot
          ? `${terminalSnapshot.sessionName} (${terminalSnapshot.lines.filter(Boolean).length} lines · ${terminalSnapshot.status})`
          : "No active terminal session",
        disabled: !terminalSnapshot,
      },
      {
        kind: "category",
        mode: "file",
        label: "@file",
        description: `Search workspace files (${workspaceFiles.length} indexed)`,
      },
    ];

    const matchingSpecials = lower
      ? specials.filter((item) => item.label.slice(1).includes(lower) || item.description.toLowerCase().includes(lower))
      : specials;

    const fileMatches: AutocompleteAction[] = lower
      ? fuzzyMatchFiles(workspaceFiles, q, 8).map((f) => ({
          kind: "file",
          path: f.path,
          name: f.name,
        }))
      : [];

    return [...matchingSpecials, ...fileMatches];
  }, [query, workspaceFiles, activeFile, editorSelection, terminalSnapshot]);

  useEffect(() => {
    setSelectedIndex(0);
  }, [query, items.length]);

  useEffect(() => {
    const handleKey = (e: KeyboardEvent) => {
      if (items.length === 0) {
        if (e.key === "Escape") {
          e.preventDefault();
          onDismiss();
        }
        return;
      }
      if (e.key === "ArrowDown") {
        e.preventDefault();
        e.stopPropagation();
        setSelectedIndex((prev) => (prev + 1) % items.length);
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        e.stopPropagation();
        setSelectedIndex((prev) => (prev - 1 + items.length) % items.length);
      } else if (e.key === "Enter" || e.key === "Tab") {
        const chosen = items[selectedIndex];
        if (chosen && !("disabled" in chosen && chosen.disabled)) {
          e.preventDefault();
          e.stopPropagation();
          onSelect(chosen);
        }
      } else if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        onDismiss();
      }
    };
    window.addEventListener("keydown", handleKey, true);
    return () => window.removeEventListener("keydown", handleKey, true);
  }, [items, selectedIndex, onSelect, onDismiss]);

  return (
    <div
      role="listbox"
      aria-label="IDE context suggestions"
      className="absolute bottom-full left-0 right-0 mb-1.5 z-40 rounded-md border border-border-strong bg-surface shadow-2xl max-h-56 overflow-y-auto"
    >
      <div className="px-2 py-1 border-b border-border bg-raised/70 text-[10px] text-muted flex items-center justify-between">
        <span>Attach IDE Context</span>
        <span>↑↓ navigate · Enter/Tab select · Esc close</span>
      </div>
      {items.length === 0 ? (
        <div className="px-2.5 py-2 text-[11px] text-muted">No matching context or files.</div>
      ) : (
        items.map((item, idx) => {
          const active = idx === selectedIndex;
          const disabled = "disabled" in item && item.disabled;
          const key = item.kind === "file" ? `file:${item.path}` : item.label;
          return (
            <button
              key={key}
              type="button"
              role="option"
              aria-selected={active}
              disabled={disabled}
              onMouseEnter={() => setSelectedIndex(idx)}
              onMouseDown={(e) => {
                e.preventDefault();
                if (!disabled) onSelect(item);
              }}
              className={`w-full text-left px-2.5 py-1.5 text-xs flex items-center gap-2 border-b border-border/40 last:border-b-0 ${
                active ? "bg-raised text-foreground" : "text-foreground/90"
              } ${disabled ? "opacity-45 cursor-not-allowed" : "hover:bg-raised/80 cursor-pointer"}`}
            >
              <span className="font-mono text-[11px] text-accent shrink-0">
                {item.kind === "file" ? item.name : item.label}
              </span>
              <span className="text-[11px] text-muted truncate">
                {item.kind === "file" ? item.path : item.description}
              </span>
            </button>
          );
        })
      )}
    </div>
  );
}
