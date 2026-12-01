import { useEffect, useState } from "react";
import type { NodeInfo } from "../lib/types";

interface PatchCableProps {
  fromX: number;
  fromY: number;
  toX: number;
  toY: number;
  speed: number;
  className?: string;
}

export function PatchCable({ fromX, fromY, toX, toY, speed, className }: PatchCableProps) {
  const [phase, setPhase] = useState(0);

  useEffect(() => {
    const t = setInterval(() => setPhase((p) => p + 0.02), 50);
    return () => clearInterval(t);
  }, []);

  // Control points for a Bezier curve bowing outward based on index.
  const cx1 = fromX + (toX - fromX) * 0.35 - 8;
  const cy1 = fromY - 18;
  const cx2 = toX - (toX - fromX) * 0.35 + 8;
  const cy2 = toY + 12;

  const pulseOffset = (speed * 0.05) % 1;

  return (
    <svg
      className={`absolute top-0 left-0 w-full h-full pointer-events-none ${className ?? ""}`}
      style={{ zIndex: 0 }}
    >
      <defs>
        <linearGradient id="cableGrad" x1="0" y1="0" x2="1" y2="0">
          <stop offset="0%" stopColor="#D97736" />
          <stop offset="50%" stopColor="#A78BFA" />
          <stop offset="100%" stopColor="#D97736" />
        </linearGradient>
        <filter id="glow" x="-20%" y="-20%" width="140%" height="140%">
          <feGaussianBlur stdDeviation="2.5" result="blur" />
          <feComposite in="SourceGraphic" in2="blur" operator="over" />
        </filter>
      </defs>
      <path
        d={`M ${fromX} ${fromY} C ${cx1} ${cy1}, ${cx2} ${cy2}, ${toX} ${toY}`}
        fill="none"
        stroke="url(#cableGrad)"
        strokeWidth={2}
        strokeDasharray="8 4"
        className=""
        style={{
          strokeDashoffset: -(phase * 100),
          filter: speed > 10 ? "url(#glow)" : "none",
          opacity: speed > 1 ? 0.9 : 0.5,
        }}
      />
    </svg>
  );
}
