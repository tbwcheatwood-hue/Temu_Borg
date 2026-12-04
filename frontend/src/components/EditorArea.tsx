// Central editor area: tabs plus a live CodeMirror editor bound to the real
// filesystem through /api/fs. Contents and dirty state survive tab switches.
import { useCallback, useEffect, useRef, useState } from "react";
import { useWorkspace } from "../lib/store";
import { fsRead, fsWrite } from "../lib/api";
import { CodeEditor } from "./EditorPane";
import { EditorTabs } from "./EditorTabs";

export function EditorArea() {
  const {
    openFiles,
    activeFileId,
    setActiveFile,
    updateFileContent,
    markFileLoaded,
    setFileDirty,
    closeFile,
    setEditorSelection,
  } = useWorkspace();
  const file = openFiles.find((f) => f.id === activeFileId) ?? null;
  const [loading, setLoading] = useState(false);

  const loadFile = useCallback(async (id: string | null) => {
    const f = openFiles.find((x) => x.id === id);
    if (!f || f.loaded) return;
    setLoading(true);
    try {
      const { content } = await fsRead(f.path);
      updateFileContent(f.id, content, false);
      markFileLoaded(f.id);
    } catch {
      // File may not be readable as text; keep empty buffer.
      updateFileContent(f.id, "", false);
      markFileLoaded(f.id);
    } finally {
      setLoading(false);
    }
  }, [openFiles, updateFileContent, markFileLoaded]);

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
    } catch (e) {
      alert(`Save failed: ${e instanceof Error ? e.message : String(e)}`);
    }
  }, [file, setFileDirty]);

  const handleClose = useCallback(
    (id: string) => {
      closeFile(id);
      const next = openFiles[0];
      if (next) setActiveFile(next.id);
      else setActiveFile(null);
    },
    [closeFile, openFiles, setActiveFile],
  );

  return (
    <div className="flex flex-col h-full min-h-0 bg-bg">
      <EditorTabs />
      {file ? (
        <div className="flex-1 relative min-h-0 overflow-hidden">
          {loading ? (
            <div className="absolute inset-0 flex items-center justify-center text-xs text-muted">loading…</div>
          ) : (
            <CodeEditor
              key={file.id}
              fileId={file.id}
              filePath={file.path}
              value={file.content}
              language={file.language}
              onChange={(v) => handleChange(file.id, v)}
              onSave={handleSave}
              readOnly={false}
            />
          )}
        </div>
      ) : (
        <div className="flex-1 flex items-center justify-center text-xs text-muted">Open a file to start editing.</div>
      )}
    </div>
  );
}
