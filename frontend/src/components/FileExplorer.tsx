// File explorer backed by the daemon /api/fs endpoints. Real files, no mocks.
import { useCallback, useEffect, useState } from "react";
import { useWorkspace } from "../lib/store";
import { fsList, fsMkdir, fsWrite, fsDelete, fsStat, type FsEntry } from "../lib/api";

export function FileExplorer() {
  const { openFile, activeActivity, mergeWorkspaceEntries, refreshWorkspaceFiles } = useWorkspace();
  const [path, setPath] = useState("");
  const [entries, setEntries] = useState<FsEntry[]>([]);
  const [tree, setTree] = useState<Map<string, FsEntry[]>>(new Map());
  const [openDirs, setOpenDirs] = useState<Set<string>>(new Set([""]));
  const [newName, setNewName] = useState("");
  const [creating, setCreating] = useState<"file" | "dir" | null>(null);

  const load = useCallback(async (p: string) => {
    try {
      const { entries } = await fsList(p);
      setEntries(entries);
      mergeWorkspaceEntries(p, entries);
    } catch {
      setEntries([]);
    }
  }, [mergeWorkspaceEntries]);

  useEffect(() => {
    if (activeActivity !== "explorer") return;
    void load(path);
  }, [path, activeActivity, load]);

  const toggleDir = async (full: string) => {
    setOpenDirs((prev) => {
      const next = new Set(prev);
      if (next.has(full)) next.delete(full);
      else next.add(full);
      return next;
    });
    if (openDirs.has(full)) return;
    if (!tree.has(full)) {
      try {
        const { entries: children } = await fsList(full);
        setTree((prev) => new Map(prev).set(full, children));
        mergeWorkspaceEntries(full, children);
      } catch {}
    }
  };

  const handleCreate = async () => {
    if (!newName.trim()) return;
    const target = path ? `${path}/${newName.trim()}` : newName.trim();
    try {
      if (creating === "dir") await fsMkdir(target);
      else await fsWrite(target, "");
      setCreating(null);
      setNewName("");
      void load(path);
      void refreshWorkspaceFiles(true);
    } catch (e) {
      alert(`Failed to create ${creating}: ${e instanceof Error ? e.message : e}`);
    }
  };

  const handleDelete = async (full: string, entry: FsEntry) => {
    if (!confirm(`Delete ${entry.name}?`)) return;
    try {
      await fsDelete(full, entry.type === "dir");
      void load(path);
      void refreshWorkspaceFiles(true);
    } catch (e) {
      alert(`Failed to delete: ${e instanceof Error ? e.message : e}`);
    }
  };

  return (
    <div className="flex flex-col h-full min-h-0 border-r border-border bg-surface">
      <div className="flex items-center gap-2 px-3 py-2 border-b border-border bg-raised">
        <h2 className="text-[11px] uppercase tracking-wider text-muted shrink-0">Explorer</h2>
        <button
          onClick={() => setPath((p) => p.split("/").slice(0, -1).join("/"))}
          className="ml-auto text-[10px] text-muted hover:text-foreground"
          disabled={path === ""}
        >
          ..
        </button>
      </div>
      <div className="px-2 py-1 border-b border-border bg-raised/30">
        <label className="text-[10px] text-muted shrink-0 whitespace-nowrap">workspace</label>
        <input
          value={path}
          onChange={(e) => setPath(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              void load(path);
            }
            if (e.key === "Escape") setPath("");
          }}
          placeholder="workspace path (e.g. .. to go up)"
          className="field flex-1 px-1 py-0.5 text-[10px] ml-1"
          title="IDE workspace root — set ide.workspace_dir in lm-swarm.toml to point at a local directory"
        />
      </div>
      <div className="flex-1 overflow-y-auto min-h-0 p-1">
        {entries.length === 0 && (
          <div className="px-2 py-1 text-[11px] text-muted">{(path ? "(empty)" : "no workspace")}</div>
        )}
        {renderEntries(entries, path, 0)}
        {creating && (
          <div className="px-2 py-1 flex gap-1">
            <input
              autoFocus
              value={newName}
              onChange={(e) => setNewName(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") handleCreate();
                if (e.key === "Escape") setCreating(null);
              }}
              placeholder={creating === "dir" ? "folder name" : "file name"}
              className="field flex-1 px-1 py-0.5 text-[10px]"
            />
            <button onClick={handleCreate} className="btn btn-primary px-1.5 py-0.5 text-[10px]">
              create
            </button>
            <button onClick={() => setCreating(null)} className="btn px-1.5 py-0.5 text-[10px]">
              cancel
            </button>
          </div>
        )}
      </div>
      <div className="px-2 py-1 border-t border-border">
        <button onClick={() => setCreating("dir")} className="w-full text-left text-[10px] text-muted py-1 hover:text-foreground">
          + New folder
        </button>
        <button onClick={() => setCreating("file")} className="w-full text-left text-[10px] text-muted py-1 hover:text-foreground">
          + New file
        </button>
      </div>
    </div>
  );

  function renderEntries(list: FsEntry[], dir: string, depth: number) {
    return list.map((entry) => {
      const full = dir ? `${dir}/${entry.name}` : entry.name;
      const expanded = openDirs.has(full);
      const children = tree.get(full);
      const hasChildren = entry.type === "dir" && (expanded ? children?.length ?? 0 > 0 : true);
      return (
        <div key={full} className="flex items-center gap-1.5 px-1.5 py-1 rounded text-xs select-none">
          <button
            onClick={() => {
              if (entry.type === "dir") void toggleDir(full);
              else openFile(full);
            }}
            className="flex items-center gap-1.5 w-full text-left"
          >
            {entry.type === "dir" ? (expanded ? "▾" : "▸") : "•"}
            <span className={`truncate ml-1 ${entry.type === "dir" ? "text-muted" : "text-foreground"}`} title={full}>
              {entry.name}
            </span>
          </button>
          {entry.type === "dir" && expanded && children && (
            <div className={`ml-${depth + 4}`}>{renderEntries(children, full, depth + 2)}</div>
          )}
          <div className="ml-auto opacity-0 group-hover:opacity-100 flex gap-1">
            <button
              onClick={(e) => {
                e.stopPropagation();
                setCreating(entry.type === "dir" ? null : "file");
              }}
              className="p-1 text-[10px] text-muted hover:text-accent"
              title="new file"
            >
              +
            </button>
            <button
              onClick={(e) => {
                e.stopPropagation();
                void handleDelete(full, entry);
              }}
              className="p-1 text-[10px] text-muted hover:text-red-400"
              title="delete"
            >
              ×
            </button>
          </div>
        </div>
      );
    });
  }
}
