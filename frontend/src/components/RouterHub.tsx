import { Power } from "lucide-react";

interface RouterHubProps {
  connected: boolean;
}

export function RouterHub({ connected }: RouterHubProps) {
  return (
    <div
      className={`absolute top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 w-32 h-32 rounded-full border-2 border-dashed transition-colors duration-300 flex items-center justify-center relative group`}
      style={{
        borderColor: connected ? "#D97736" : "#272A30",
        background: connected
          ? "radial-gradient(circle at center, rgba(217,119,54,0.12) 0%, transparent 60%)"
          : "rgba(28,31,35,0.6)",
        boxShadow: connected
          ? "0 0 24px rgba(217,119,54,0.35), inset 0 0 16px rgba(217,119,54,0.1)"
          : "0 0 0 0",
      }}
    >
      <div className="absolute inset-0 border rounded-full border-dashed border-current animate-pulse opacity-50" />
      <div className="absolute inset-1 rounded-full border border-current opacity-20" />
      <Power
        className="w-10 h-10 text-copper group-hover:text-lavender transition-colors"
      />
      <span className="absolute bottom-[-28px] left-1/2 -translate-x-1/2 text-[10px] uppercase tracking-widest text-muted opacity-70">
        swarm router
      </span>
    </div>
  );
}
