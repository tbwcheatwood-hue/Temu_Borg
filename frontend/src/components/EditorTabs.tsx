// Editor tabs with dirty indicators. File contents live in the workspace
// store and are synchronized with the real editor instances.
import { useCallback } from "react";
import { useWorkspace } from "../lib/store";

interface EditorTabProps {
  file: ReturnType<typeof useWorkspace>["openFiles"][number];
  active: boolean;
  onSelect: (id: string) => void;
  onClose: (id: string) => void;
}

export function EditorTab({ file, active, onSelect, onClose }: EditorTabProps) {
  return (
    <button
      key={file.id}
      onClick={() => onSelect(file.id)}
      onMouseDown={(e) => e.preventDefault()}
      className={`flex items-center gap-1.5 px-2 py-1.5 text-xs border-b border-transparent ${active ? "border-accent bg-raised/40 text-foreground" : "text-muted hover:text-foreground hover:bg-raised/30"}`}
    >
      <span className={`shrink-0 truncate max-w-[14rem] ${file.dirty ? "text-accent" : ""}`} title={file.path}>
        {file.dirty ? "● " : ""}{file.name}
      </span>
      <button
        onClick={(e) => {
          e.stopPropagation();
          onClose(file.id);
        }}
        className="ml-1 shrink-0 p-0 opacity-0 group-hover:opacity-100 text-[10px] text-muted hover:text-red-400"
      >
        ×
      </button>
    </button>
  );
}

export function EditorTabs() {
  const { openFiles, activeFileId, setActiveFile, closeFile, closeOthers } = useWorkspace();

  return (
    <div className="border-b border-border bg-raised/60 flex flex-wrap items-center gap-0.5 px-2 py-1 overflow-x-auto">
      <span className="text-[10px] text-muted shrink-0 whitespace-nowrap">open</span>
      {openFiles.map((file) => (
        <EditorTab
          key={file.id}
          file={file}
          active={file.id === activeFileId}
          onSelect={setActiveFile}
          onClose={closeFile}
        />
      ))}
      {openFiles.length > 1 && (
        <button
          onClick={() => {
            const id = activeFileId;
            if (!id) return;
            closeOthers(id);
          }}
          className="ml-auto text-[10px] text-muted hover:text-foreground px-1 py-1"
          title="Close other tabs"
        >
          close others
        </button>
      )}
    </div>
  );
}
