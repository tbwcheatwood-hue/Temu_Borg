import type { NodeMode } from "../lib/api";
import { nextMode, roleLabel, roleTone } from "../lib/roleHelpers";

interface RoleModeSwitchProps {
  mode: NodeMode;
  busy?: boolean;
  disabled?: boolean;
  onChange: (next: NodeMode) => void;
  className?: string;
}

/**
 * Oversized mechanical rocker for the live coordinator/worker role.
 *
 * Physics and colours come from `role-switch*` classes in `index.css`, so the
 * Copper-Slate and Lavender-Olive palettes both drive the same switch.
 */
export function RoleModeSwitch({
  mode,
  busy = false,
  disabled = false,
  onChange,
  className = "",
}: RoleModeSwitchProps) {
  const next = nextMode(mode);
  const blocked = disabled || busy;

  return (
    <button
      type="button"
      role="switch"
      aria-checked={mode === "coordinator"}
      aria-label={`Node mode: ${roleLabel(mode)}. Click to switch to ${roleLabel(next).toLowerCase()}.`}
      data-mode={mode}
      disabled={blocked}
      onClick={() => onChange(next)}
      className={`role-switch ${className}`}
      title={
        blocked
          ? "Admin key required, or a role change is already in progress."
          : `This node is ${roleLabel(mode).toLowerCase()}. Click to make it ${roleLabel(next).toLowerCase()}.`
      }
    >
      <span
        className={`led-dot role-switch-led ${
          roleTone(mode) === "success" ? "led-dot-success" : "led-dot-warn"
        }`}
        aria-hidden="true"
      />
      <span className="role-switch-track">
        <span className="role-switch-knob" aria-hidden="true" />
        <span className="role-switch-option" data-role="coordinator">
          COORDINATOR
        </span>
        <span className="role-switch-option" data-role="worker">
          WORKER
        </span>
      </span>
    </button>
  );
}
