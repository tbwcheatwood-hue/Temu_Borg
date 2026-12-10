// Center tab strip: open files, Chat Output and Triage share one strip so the
// transcript has room without hiding the editor.
import { useWorkspace } from "../lib/store";

interface EditorTabProps {
  file: ReturnType<typeof useWorkspace>["openFiles"][number];
  active: boolean;
  onSelect: (id: string) => void;
  onClose: (id: string) => void;
}

export function EditorTab({ file, active, onSelect, onClose }: EditorTabProps) {
  return (
    <div
      role="tab"
      aria-selected={active}
      tabIndex={0}
      onClick={() => onSelect(file.id)}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          onSelect(file.id);
        }
      }}
      onMouseDown={(e) => e.preventDefault()}
      className={`group inline-flex items-center gap-1.5 px-2.5 py-1 text-xs rounded-t border cursor-pointer shrink-0 transition-colors ${
        active
          ? "border-border-strong border-b-transparent bg-canvas text-foreground shadow-[inset_0_2px_0_rgb(var(--accent-rgb))]"
          : "border-transparent text-muted hover:text-foreground hover:bg-elevated/50"
      }`}
    >
      <span
        className={`shrink-0 truncate max-w-[14rem] ${file.dirty ? "text-accent font-medium" : ""}`}
        title={file.path}
      >
        {file.dirty ? "● " : ""}
        {file.name}
      </span>
      <button
        type="button"
        onClick={(e) => {
          e.stopPropagation();
          onClose(file.id);
        }}
        className="ml-0.5 shrink-0 px-1 rounded opacity-50 group-hover:opacity-100 text-[11px] text-muted hover:text-destructive hover:bg-destructive/10"
        aria-label={`Close ${file.name}`}
      >
        ×
      </button>
    </div>
  );
}

function CenterButton({
  active,
  label,
  hint,
  badge,
  onClick,
}: {
  active: boolean;
  label: string;
  hint: string;
  badge?: number;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      role="tab"
      aria-selected={active}
      onClick={onClick}
      className={`relative inline-flex items-center gap-1.5 px-2.5 py-1 text-xs rounded-t border shrink-0 transition-colors ${
        active
          ? "border-border-strong border-b-transparent bg-canvas text-foreground shadow-[inset_0_2px_0_rgb(var(--accent-rgb))]"
          : "border-transparent text-muted hover:text-foreground hover:bg-elevated/50"
      }`}
      title={hint}
    >
      <span>{label}</span>
      {badge ? (
        <span
          className="min-w-[1.1rem] rounded-full bg-accent text-accent-ink text-[9px] px-1 text-center font-semibold"
          aria-label={`${badge} unread`}
        >
          {badge > 9 ? "9+" : badge}
        </span>
      ) : null}
    </button>
  );
}

export function EditorTabs() {
  const {
    openFiles,
    activeFileId,
    setActiveFile,
    closeFile,
    closeOthers,
    centerTab,
    setCenterTab,
    chatUnread,
  } = useWorkspace();

  return (
    <div
      role="tablist"
      className="sticky top-0 z-10 border-b border-border bg-elevated/70 flex items-center gap-1 px-2 pt-1 overflow-x-auto shrink-0"
    >
      <span className="text-[10px] uppercase tracking-wider text-muted shrink-0 whitespace-nowrap pb-1 mr-1">
        Editor
      </span>
      {openFiles.map((file) => (
        <EditorTab
          key={file.id}
          file={file}
          active={centerTab.kind === "files" && file.id === activeFileId}
          onSelect={(id) => {
            setCenterTab({ kind: "files" });
            setActiveFile(id);
          }}
          onClose={closeFile}
        />
      ))}
      <span className="w-px h-4 bg-border shrink-0 mx-0.5" aria-hidden="true" />
      <CenterButton
        active={centerTab.kind === "chat"}
        label="Chat Output"
        hint="Full conversation and streaming reply"
        badge={centerTab.kind === "chat" ? 0 : chatUnread}
        onClick={() => setCenterTab({ kind: "chat" })}
      />
      <CenterButton
        active={centerTab.kind === "triage"}
        label="Triage"
        hint="Structured diagnostic checks and evidence"
        onClick={() => setCenterTab({ kind: "triage" })}
      />
      {openFiles.length > 1 && (
        <button
          type="button"
          onClick={() => {
            const id = activeFileId;
            if (!id) return;
            closeOthers(id);
          }}
          className="ml-auto mb-1 btn text-[10px] text-muted hover:text-foreground px-1.5 py-0.5 shrink-0"
          title="Close other tabs"
        >
          close others
        </button>
      )}
    </div>
  );
}
