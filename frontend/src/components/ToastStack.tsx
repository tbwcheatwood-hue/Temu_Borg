import { useToasts, type ToastItem } from "../lib/store";

const TONE_BORDER: Record<ToastItem["tone"], string> = {
  info: "border-accent/45",
  success: "border-success/50",
  warning: "border-warning/60",
  danger: "border-destructive/65",
};

const TONE_LED: Record<ToastItem["tone"], string> = {
  info: "led-dot-accent",
  success: "led-dot-success",
  warning: "led-dot-warn",
  danger: "led-dot-danger",
};

export function ToastStack() {
  const { toasts, dismissToast } = useToasts();

  if (toasts.length === 0) return null;

  return (
    <div
      aria-live="polite"
      aria-atomic="false"
      className="fixed bottom-8 right-3 z-[45] pointer-events-none flex flex-col gap-2 w-80 max-w-[calc(100vw-1.5rem)]"
    >
      {toasts.map((toast) => (
        <div
          key={toast.id}
          role="status"
          className={`pointer-events-auto rounded-md border bg-elevated/95 backdrop-blur-sm shadow-2xl px-3 py-2 text-xs flex items-start gap-2 ${TONE_BORDER[toast.tone]}`}
        >
          <span className={`led-dot mt-1 ${TONE_LED[toast.tone]}`} aria-hidden="true" />
          <div className="min-w-0 flex-1">
            <div className="font-medium text-foreground leading-snug">{toast.title}</div>
            {toast.detail && (
              <div className="text-[11px] text-muted mt-0.5 break-words">{toast.detail}</div>
            )}
            {toast.action && (
              <button
                type="button"
                onClick={() => {
                  toast.action?.onClick();
                  dismissToast(toast.id);
                }}
                className="btn mt-1.5 px-2 py-0.5 text-[10px] border-accent/60 text-foreground"
              >
                {toast.action.label}
              </button>
            )}
          </div>
          <button
            type="button"
            onClick={() => dismissToast(toast.id)}
            className="text-muted hover:text-foreground text-xs leading-none px-1"
            aria-label="Dismiss notification"
          >
            ×
          </button>
        </div>
      ))}
    </div>
  );
}
