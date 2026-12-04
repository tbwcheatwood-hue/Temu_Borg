import { useState } from "react";
import {
  ApiError,
  fsApply,
  fsRead,
  fsRevert,
  type DiffDecisionRecord,
  type FileEditRequest,
} from "../lib/api";
import type { DetectedFileChange } from "../lib/diffParser";
import { useWorkspace } from "../lib/store";

interface DiffCardsProps {
  changes: DetectedFileChange[];
  decisions: Record<string, DiffDecisionRecord>;
  onDecisionsChange: (updates: Record<string, DiffDecisionRecord>) => void;
}

function toEditRequest(change: DetectedFileChange, expectedSha256?: string): FileEditRequest {
  if (change.mode === "unified_diff") {
    return {
      path: change.path,
      mode: "unified_diff",
      diff: change.diff ?? "",
      expected_sha256: expectedSha256,
      create_if_missing: change.createIfMissing,
    };
  }
  if (change.mode === "search_replace") {
    return {
      path: change.path,
      mode: "search_replace",
      search: change.search ?? "",
      replace: change.replace ?? "",
      expected_sha256: expectedSha256,
      create_if_missing: change.createIfMissing,
    };
  }
  return {
    path: change.path,
    mode: "full_replace",
    content: change.content ?? "",
    expected_sha256: expectedSha256,
    create_if_missing: change.createIfMissing,
  };
}

function statusBadgeStyle(status: DiffDecisionRecord["status"]): string {
  switch (status) {
    case "applied":
      return "border-emerald-500/40 text-emerald-300 bg-emerald-500/10";
    case "rejected":
      return "border-border text-muted bg-raised/50";
    case "reverted":
      return "border-sky-500/40 text-sky-300 bg-sky-500/10";
    case "conflict":
      return "border-amber-500/40 text-amber-300 bg-amber-500/10";
    case "failed":
      return "border-red-500/40 text-red-300 bg-red-500/10";
    default:
      return "border-accent/40 text-accent bg-accent/10";
  }
}

export function DiffCardGroup({ changes, decisions, onDecisionsChange }: DiffCardsProps) {
  const { openFile, reloadOpenFile, openFiles } = useWorkspace();
  const [busyIds, setBusyIds] = useState<Record<string, boolean>>({});
  const [previewOpen, setPreviewOpen] = useState<Record<string, boolean>>({});
  const [beforeText, setBeforeText] = useState<Record<string, string>>({});
  const [batchBusy, setBatchBusy] = useState(false);

  if (changes.length === 0) return null;

  const loadOriginalFor = async (path: string): Promise<{ sha256?: string; exists: boolean; content: string }> => {
    try {
      const res = await fsRead(path);
      setBeforeText((prev) => ({ ...prev, [path]: res.content }));
      return { sha256: res.sha256, exists: true, content: res.content };
    } catch (e) {
      if (e instanceof ApiError && (e.status === 404 || e.status === 400)) {
        return { exists: false, content: "" };
      }
      const open = openFiles.find((f) => f.path === path);
      return { exists: Boolean(open), content: open?.content ?? "" };
    }
  };

  const applyOne = async (change: DetectedFileChange) => {
    setBusyIds((prev) => ({ ...prev, [change.id]: true }));
    try {
      const current = await loadOriginalFor(change.path);
      const edit = toEditRequest(change, current.exists ? current.sha256 : undefined);
      if (!current.exists && change.mode !== "full_replace" && !change.createIfMissing) {
        onDecisionsChange({
          [change.id]: {
            status: "failed",
            error: `${change.path} does not exist in workspace`,
          },
        });
        return;
      }
      const res = await fsApply([edit]);
      const applied = res.files[0];
      if (applied) {
        reloadOpenFile(applied.path, applied.content, true);
      }
      onDecisionsChange({
        [change.id]: {
          status: "applied",
          snapshotId: res.snapshot_id,
        },
      });
    } catch (e) {
      const conflict = e instanceof ApiError && e.status === 409;
      onDecisionsChange({
        [change.id]: {
          status: conflict ? "conflict" : "failed",
          error: e instanceof Error ? e.message : String(e),
        },
      });
    } finally {
      setBusyIds((prev) => ({ ...prev, [change.id]: false }));
    }
  };

  const revertOne = async (change: DetectedFileChange, force = false) => {
    const rec = decisions[change.id];
    if (!rec?.snapshotId) return;
    const sharedSnapshotId = rec.snapshotId;
    const affectedIds = changes
      .filter((c) => decisions[c.id]?.snapshotId === sharedSnapshotId)
      .map((c) => c.id);
    setBusyIds((prev) => {
      const next = { ...prev, [change.id]: true };
      for (const id of affectedIds) next[id] = true;
      return next;
    });
    try {
      const res = await fsRevert(sharedSnapshotId, force);
      for (const file of res.files) {
        if (file.restored && file.content != null) {
          reloadOpenFile(file.path, file.content, true);
        }
      }
      const updates: Record<string, DiffDecisionRecord> = {};
      for (const id of affectedIds.length ? affectedIds : [change.id]) {
        updates[id] = { status: "reverted", snapshotId: sharedSnapshotId };
      }
      onDecisionsChange(updates);
    } catch (e) {
      const conflict = e instanceof ApiError && e.status === 409;
      const updates: Record<string, DiffDecisionRecord> = {};
      for (const id of affectedIds.length ? affectedIds : [change.id]) {
        updates[id] = {
          status: conflict ? "conflict" : "failed",
          snapshotId: sharedSnapshotId,
          error: e instanceof Error ? e.message : String(e),
        };
      }
      onDecisionsChange(updates);
    } finally {
      setBusyIds((prev) => {
        const next = { ...prev, [change.id]: false };
        for (const id of affectedIds) next[id] = false;
        return next;
      });
    }
  };

  const applyAllProposed = async () => {
    const pending = changes.filter((c) => {
      const st = decisions[c.id]?.status ?? "proposed";
      return st === "proposed" || st === "failed" || st === "conflict" || st === "reverted";
    });
    if (pending.length === 0) return;

    // If multiple edits target the same file, apply sequentially; otherwise transactional single batch!
    const uniquePaths = new Set(pending.map((c) => c.path));
    setBatchBusy(true);
    try {
      if (uniquePaths.size === pending.length) {
        const edits: FileEditRequest[] = [];
        for (const c of pending) {
          const cur = await loadOriginalFor(c.path);
          edits.push(toEditRequest(c, cur.exists ? cur.sha256 : undefined));
        }
        const res = await fsApply(edits);
        for (const f of res.files) {
          reloadOpenFile(f.path, f.content, true);
        }
        const updates: Record<string, DiffDecisionRecord> = {};
        for (const c of pending) {
          updates[c.id] = { status: "applied", snapshotId: res.snapshot_id };
        }
        onDecisionsChange(updates);
      } else {
        for (const c of pending) {
          await applyOne(c);
        }
      }
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      const status = e instanceof ApiError && e.status === 409 ? "conflict" : "failed";
      const updates: Record<string, DiffDecisionRecord> = {};
      for (const c of pending) {
        updates[c.id] = { status, error: msg };
      }
      onDecisionsChange(updates);
    } finally {
      setBatchBusy(false);
    }
  };

  const togglePreview = async (change: DetectedFileChange) => {
    const next = !previewOpen[change.id];
    setPreviewOpen((prev) => ({ ...prev, [change.id]: next }));
    if (next && !(change.path in beforeText)) {
      await loadOriginalFor(change.path);
    }
  };

  const pendingCount = changes.filter((c) => {
    const st = decisions[c.id]?.status ?? "proposed";
    return st === "proposed" || st === "reverted";
  }).length;
  const appliedWithSnapshot = changes.filter(
    (c) => decisions[c.id]?.status === "applied" && Boolean(decisions[c.id]?.snapshotId),
  );
  const sharedAppliedSnapshotId =
    appliedWithSnapshot.length > 1 &&
    appliedWithSnapshot.every(
      (c) => decisions[c.id]?.snapshotId === decisions[appliedWithSnapshot[0].id]?.snapshotId,
    )
      ? decisions[appliedWithSnapshot[0].id]?.snapshotId
      : undefined;

  return (
    <div className="mt-2 space-y-2 border-t border-border/70 pt-2">
      {changes.length > 1 && (
        <div className="flex items-center justify-between gap-2 text-[10px] text-muted px-1">
          <span>{changes.length} proposed file modifications</span>
          <div className="flex items-center gap-1">
            {sharedAppliedSnapshotId && (
              <button
                type="button"
                disabled={batchBusy}
                onClick={() => void revertOne(appliedWithSnapshot[0], false)}
                className="btn px-2 py-0.5 text-[10px] text-amber-300 border-amber-500/40 hover:bg-amber-500/10"
              >
                Revert All
              </button>
            )}
            {pendingCount > 0 && (
              <button
                type="button"
                disabled={batchBusy}
                onClick={() => void applyAllProposed()}
                className="btn btn-primary px-2 py-0.5 text-[10px]"
              >
                {batchBusy ? "Applying…" : `Apply All (${pendingCount})`}
              </button>
            )}
          </div>
        </div>
      )}

      {changes.map((change) => {
        const rec = decisions[change.id] ?? { status: "proposed" as const };
        const isBusy = Boolean(busyIds[change.id]) || batchBusy;
        const showPreview = Boolean(previewOpen[change.id]);

        return (
          <div key={change.id} className="rounded-md border border-border bg-[#0c0c0f] overflow-hidden text-xs">
            <div className="flex flex-wrap items-center gap-1.5 px-2.5 py-1.5 border-b border-border bg-raised/70 text-[11px]">
              <button
                type="button"
                onClick={() => openFile(change.path)}
                className="font-mono text-foreground hover:text-accent truncate max-w-[14rem] text-left"
                title={`Open ${change.path}`}
              >
                {change.path}
              </button>
              <span className="text-[10px] font-mono text-emerald-400">+{change.addedLines}</span>
              <span className="text-[10px] font-mono text-red-400">-{change.removedLines}</span>
              <span className={`pill px-1.5 py-0 text-[10px] ${statusBadgeStyle(rec.status)}`}>
                {rec.status}
              </span>

              <div className="ml-auto flex items-center gap-1">
                <button
                  type="button"
                  onClick={() => void togglePreview(change)}
                  className="btn px-1.5 py-0.5 text-[10px] text-muted hover:text-foreground"
                >
                  {showPreview ? "Hide Preview" : "Before/After"}
                </button>
                {(rec.status === "proposed" || rec.status === "failed" || rec.status === "reverted") && (
                  <>
                    <button
                      type="button"
                      disabled={isBusy}
                      onClick={() => void applyOne(change)}
                      className="btn btn-primary px-2 py-0.5 text-[10px]"
                    >
                      {isBusy ? "Applying…" : "Apply"}
                    </button>
                    {rec.status === "proposed" && (
                      <button
                        type="button"
                        disabled={isBusy}
                        onClick={() => onDecisionsChange({ [change.id]: { status: "rejected" } })}
                        className="btn px-2 py-0.5 text-[10px] text-muted hover:text-foreground"
                      >
                        Reject
                      </button>
                    )}
                  </>
                )}
                {rec.status === "applied" && rec.snapshotId && (
                  <button
                    type="button"
                    disabled={isBusy}
                    onClick={() => void revertOne(change, false)}
                    className="btn px-2 py-0.5 text-[10px] text-amber-300 border-amber-500/40 hover:bg-amber-500/10"
                  >
                    {isBusy ? "Reverting…" : "Undo / Revert"}
                  </button>
                )}
                {rec.status === "conflict" && rec.snapshotId && (
                  <button
                    type="button"
                    disabled={isBusy}
                    onClick={() => void revertOne(change, true)}
                    className="btn px-2 py-0.5 text-[10px] text-red-300 border-red-500/40 hover:bg-red-500/10"
                    title="Force revert over external modifications"
                  >
                    Force Revert
                  </button>
                )}
                {rec.status === "conflict" && !rec.snapshotId && (
                  <button
                    type="button"
                    disabled={isBusy}
                    onClick={() => void applyOne(change)}
                    className="btn px-2 py-0.5 text-[10px] text-amber-300 border-amber-500/40"
                  >
                    Retry Apply
                  </button>
                )}
              </div>
            </div>

            {rec.error && (
              <div className="px-2.5 py-1 border-b border-border/60 bg-red-500/10 text-[10px] text-red-300 break-words">
                {rec.error}
              </div>
            )}

            {/* Diff body */}
            <div className="max-h-56 overflow-auto font-mono text-[11px] leading-relaxed p-2 space-y-0.5">
              {change.mode === "unified_diff" &&
                (change.diff ?? "").split("\n").map((line, idx) => {
                  const cls = line.startsWith("+") && !line.startsWith("+++")
                    ? "bg-emerald-500/10 text-emerald-300"
                    : line.startsWith("-") && !line.startsWith("---")
                      ? "bg-red-500/10 text-red-300"
                      : line.startsWith("@@")
                        ? "text-accent"
                        : "text-muted";
                  return (
                    <div key={idx} className={`px-1 whitespace-pre ${cls}`}>
                      {line || " "}
                    </div>
                  );
                })}
              {change.mode === "search_replace" && (
                <>
                  {(change.search ?? "").split("\n").map((line, idx) => (
                    <div key={`s-${idx}`} className="px-1 whitespace-pre bg-red-500/10 text-red-300">
                      - {line}
                    </div>
                  ))}
                  {(change.replace ?? "").split("\n").map((line, idx) => (
                    <div key={`r-${idx}`} className="px-1 whitespace-pre bg-emerald-500/10 text-emerald-300">
                      + {line}
                    </div>
                  ))}
                </>
              )}
              {change.mode === "full_replace" &&
                (change.content ?? "").split("\n").slice(0, 60).map((line, idx) => (
                  <div key={idx} className="px-1 whitespace-pre bg-emerald-500/10 text-emerald-300">
                    + {line}
                  </div>
                ))}
            </div>

            {showPreview && (
              <div className="grid grid-cols-2 gap-1 border-t border-border bg-bg/60 p-2 text-[10px] font-mono">
                <div className="overflow-auto max-h-40 border border-border/60 rounded p-1.5">
                  <div className="text-muted uppercase mb-1">Before (Disk)</div>
                  <pre className="whitespace-pre-wrap text-muted">
                    {beforeText[change.path] !== undefined
                      ? beforeText[change.path].slice(0, 3000) || "(empty)"
                      : "(new file)"}
                  </pre>
                </div>
                <div className="overflow-auto max-h-40 border border-border/60 rounded p-1.5">
                  <div className="text-muted uppercase mb-1">Proposed Change</div>
                  <pre className="whitespace-pre-wrap text-foreground">
                    {(change.replace ?? change.content ?? change.diff ?? "").slice(0, 3000)}
                  </pre>
                </div>
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}
