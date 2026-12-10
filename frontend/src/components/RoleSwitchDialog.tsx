import { useEffect } from "react";
import type { NodeRoleConflict } from "../lib/api";
import { describeRoleConflict } from "../lib/roleHelpers";

interface RoleSwitchDialogProps {
  conflict: NodeRoleConflict;
  busy: boolean;
  onCancel: () => void;
  onForce: () => void;
}

/** Compact guard dialog shown when `/api/node/role` returns 409. */
export function RoleSwitchDialog({ conflict, busy, onCancel, onForce }: RoleSwitchDialogProps) {
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onCancel();
      }
    };
    window.addEventListener("keydown", onKey, { capture: true });
    return () => window.removeEventListener("keydown", onKey, { capture: true });
  }, [onCancel]);

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-canvas/70 backdrop-blur-sm p-4"
      onClick={onCancel}
      role="presentation"
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="role-switch-title"
        className="w-[30rem] max-w-full max-h-full overflow-y-auto rounded-lg border border-border-strong bg-panel shadow-2xl text-xs"
        onClick={(event) => event.stopPropagation()}
      >
        <div className="flex items-center gap-2 border-b border-border px-4 py-2.5">
          <span className="led-dot led-dot-warn" aria-hidden="true" />
          <h2 id="role-switch-title" className="text-sm font-semibold text-foreground">
            Switch node mode?
          </h2>
        </div>
        <div className="space-y-2 px-4 py-3">
          <p className="text-foreground leading-relaxed">{describeRoleConflict(conflict)}</p>
          <p className="text-muted">
            The switch changes live behavior, the heartbeat, and the TOML config. Nothing restarts.
          </p>
        </div>
        <div className="flex items-center justify-end gap-2 border-t border-border px-4 py-2.5">
          <button type="button" className="btn px-3 py-1" onClick={onCancel} disabled={busy}>
            Cancel
          </button>
          <button
            type="button"
            className="btn btn-primary px-3 py-1"
            onClick={onForce}
            disabled={busy}
          >
            {busy ? "Switching…" : "Force Switch"}
          </button>
        </div>
      </div>
    </div>
  );
}
