import type { ReactNode } from "react";

export type TactileVariant = "accent" | "success" | "warning" | "danger";

interface TactileSwitchProps {
  pressed: boolean;
  onClick: () => void;
  disabled?: boolean;
  variant?: TactileVariant;
  label: ReactNode;
  shortcut?: string;
  title?: string;
  size?: "xs" | "sm";
  className?: string;
}

const ACTIVE_CLASS: Record<TactileVariant, string> = {
  accent: "tactile-switch-on",
  success: "tactile-switch-success",
  warning: "tactile-switch-warn",
  danger: "tactile-switch-danger",
};

const LED_ACTIVE_CLASS: Record<TactileVariant, string> = {
  accent: "led-dot-accent",
  success: "led-dot-success",
  warning: "led-dot-warn",
  danger: "led-dot-danger",
};

export function TactileSwitch({
  pressed,
  onClick,
  disabled = false,
  variant = "accent",
  label,
  shortcut,
  title,
  size = "xs",
  className = "",
}: TactileSwitchProps) {
  const pad = size === "sm" ? "px-2.5 py-1 text-[11px]" : "px-2 py-0.5 text-[10px]";
  const activeCls = pressed ? ACTIVE_CLASS[variant] : "";
  const ledCls = pressed ? LED_ACTIVE_CLASS[variant] : "";

  return (
    <button
      type="button"
      aria-pressed={pressed}
      disabled={disabled}
      onClick={onClick}
      title={title}
      className={`tactile-switch ${pad} ${activeCls} ${className}`}
    >
      <span className={`led-dot ${ledCls}`} aria-hidden="true" />
      <span className="whitespace-nowrap">{label}</span>
      {shortcut && <kbd className="kbd-cap">{shortcut}</kbd>}
    </button>
  );
}
