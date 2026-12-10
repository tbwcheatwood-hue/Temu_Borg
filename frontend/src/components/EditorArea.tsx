// Central editor area: tabs plus a live CodeMirror editor bound to the real
// filesystem through /api/fs. Contents and dirty state survive tab switches.
import { Component, Suspense, lazy, memo, useCallback, useEffect, useState, type ReactNode } from "react";
import { useWorkspace } from "../lib/store";
import { fsRead, fsWrite } from "../lib/api";
import { EditorTabs } from "./EditorTabs";
import { ChatOutput } from "./ChatOutput";
import { TriagePanel } from "./TriagePanel";

// CodeMirror and its language modes are a 630 kB chunk. Load them on the first
// opened file, not on the initial console load.
const CodeEditor = lazy(() =>
  import("./EditorPane").then((module) => ({ default: module.CodeEditor })),
);

class EditorBoundary extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false };

  static getDerivedStateFromError() {
    return { failed: true };
  }

  render() {
    if (this.state.failed) {
      return (
        <div className="lazy-panel lazy-panel-error">
          <span>The code editor failed to load.</span>
          <button type="button" className="btn px-2 py-0.5 text-[10px]" onClick={() => window.location.reload()}>
            Retry
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

export const EditorArea = memo(function EditorArea() {
  const {
    openFiles,
    activeFileId,
    updateFileContent,
    markFileLoaded,
    setFileDirty,
    setEditorSelection,
    setActiveActivity,
    setSidebarCollapsed,
    setCommandPaletteOpen,
    dispatchTerminalAction,
    requestPipelineLaunch,
    pushToast,
    centerTab,
  } = useWorkspace();
  const file = openFiles.find((f) => f.id === activeFileId) ?? null;
  const [loading, setLoading] = useState(false);

  const loadFile = useCallback(
    async (id: string | null) => {
      const f = openFiles.find((x) => x.id === id);
      if (!f || f.loaded) return;
      setLoading(true);
      try {
        const { content } = await fsRead(f.path);
        updateFileContent(f.id, content, false);
        markFileLoaded(f.id);
      } catch {
        updateFileContent(f.id, "", false);
        markFileLoaded(f.id);
      } finally {
        setLoading(false);
      }
    },
    [openFiles, updateFileContent, markFileLoaded],
  );

  useEffect(() => {
    if (activeFileId) void loadFile(activeFileId);
    else setEditorSelection(null);
  }, [activeFileId, loadFile, setEditorSelection]);

  const handleChange = useCallback(
    (id: string, value: string) => {
      updateFileContent(id, value, true);
    },
    [updateFileContent],
  );

  const handleSave = useCallback(async () => {
    if (!file) return;
    try {
      await fsWrite(file.path, file.content);
      setFileDirty(file.id, false);
      pushToast({ tone: "success", title: `Saved ${file.name}`, detail: file.path });
    } catch (e) {
      pushToast({
        tone: "danger",
        title: `Save failed: ${file.name}`,
        detail: e instanceof Error ? e.message : String(e),
      });
    }
  }, [file, pushToast, setFileDirty]);

  if (centerTab.kind === "chat") {
    return (
      <div className="flex flex-col h-full min-h-0 bg-canvas">
        <EditorTabs />
        <div className="flex-1 min-h-0">
          <ChatOutput />
        </div>
      </div>
    );
  }

  if (centerTab.kind === "triage") {
    return (
      <div className="flex flex-col h-full min-h-0 bg-canvas">
        <EditorTabs />
        <div className="flex-1 min-h-0">
          <TriagePanel />
        </div>
      </div>
    );
  }

  return (
    <div className="flex flex-col h-full min-h-0 bg-canvas">
      <EditorTabs />
      {file ? (
        <div className="flex-1 relative min-h-0 overflow-hidden">
          {loading ? (
            <div className="absolute inset-0 flex items-center justify-center text-xs text-muted">
              loading…
            </div>
          ) : (
            <EditorBoundary>
              <Suspense
                fallback={
                  <div className="lazy-panel" role="status" aria-live="polite">
                    Loading editor…
                  </div>
                }
              >
                <CodeEditor
                  key={file.id}
                  fileId={file.id}
                  filePath={file.path}
                  value={file.content}
                  language={file.language}
                  loaded={Boolean(file.loaded)}
                  onChange={(v) => handleChange(file.id, v)}
                  onSave={handleSave}
                  readOnly={false}
                />
              </Suspense>
            </EditorBoundary>
          )}
        </div>
      ) : (
        <div className="flex-1 flex items-center justify-center p-6">
          <div className="card max-w-md w-full p-5 space-y-4 bg-panel/90">
            <div className="space-y-1">
              <div className="text-sm font-semibold text-foreground">Temu Borg Swarm Workspace</div>
              <div className="text-xs text-muted">
                Open a file from the explorer, launch an orchestrated pipeline, or connect to any Tailscale node shell.
              </div>
            </div>
            <div className="grid grid-cols-2 gap-2 text-xs">
              <button
                type="button"
                onClick={() => {
                  setActiveActivity("explorer");
                  setSidebarCollapsed(false);
                }}
                className="btn px-3 py-2 text-left"
              >
                <div className="font-medium text-foreground">Browse Files</div>
                <div className="text-[10px] text-muted">Open workspace explorer</div>
              </button>
              <button
                type="button"
                onClick={() => setCommandPaletteOpen(true)}
                className="btn px-3 py-2 text-left"
              >
                <div className="font-medium text-foreground inline-flex items-center gap-1.5">
                  <span>Command Palette</span>
                  <kbd className="kbd-cap">Ctrl+Shift+P</kbd>
                </div>
                <div className="text-[10px] text-muted">Jump to file, node, or action</div>
              </button>
              <button
                type="button"
                onClick={() => requestPipelineLaunch({})}
                className="btn px-3 py-2 text-left"
              >
                <div className="font-medium text-foreground">Run Preset Pipeline</div>
                <div className="text-[10px] text-muted">Architect → Coder → Critic</div>
              </button>
              <button
                type="button"
                onClick={() => dispatchTerminalAction({ kind: "new-tab" })}
                className="btn btn-primary px-3 py-2 text-left"
              >
                <div className="font-semibold">New Node Terminal</div>
                <div className="text-[10px] opacity-85">Persistent PTY shell</div>
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
});
