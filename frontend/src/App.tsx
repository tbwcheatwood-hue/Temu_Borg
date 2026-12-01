import { useCallback, useEffect, useRef, useState } from "react";
import { RouterHub } from "./components/RouterHub";
import { NodeCard } from "./components/NodeCard";
import { PatchCable } from "./components/PatchCable";
import { CommandDrawer } from "./components/CommandDrawer";
import { NodeDetail } from "./components/NodeDetail";
import { useTelemetry } from "./hooks/useTelemetry";
import type { NodeInfo, TelemetrySample } from "./lib/types";

export default function App() {
  const [nodes, setNodes] = useState<NodeInfo[]>([]);
  const [detail, setDetail] = useState<string | null>(null);
  const canvasRef = useRef<HTMLDivElement>(null);
  const {
    telemetry,
    connected,
    gatewayUrl,
    sendCommand,
    connect,
    disconnect,
  } = useTelemetry();

  // Build node map from telemetry samples.
  useEffect(() => {
    const map = new Map<string, NodeInfo>();
    for (const sample of Object.values(telemetry)) {
      map.set(sample.nodeId, {
        id: sample.nodeId,
        name: sample.nodeId,
        os: "unknown",
        arch: "unknown",
        trust: sample.trust ?? "unknown",
        online: sample.online ?? true,
        hardware: sample.hardware,
        link: sample.link,
        roles: sample.roles ?? [],
        model: sample.activeModel,
        loadState: sample.loadState ?? "unknown",
        queueDepth: sample.queueDepth ?? 0,
        tokensPerSec: sample.tokensPerSec ?? 0,
        healthScore: sample.healthScore ?? 1,
      });
    }
    setNodes(Array.from(map.values()));
  }, [telemetry]);

  const positionNode = useCallback((index: number, total: number) => {
    const angle = (index / Math.max(total, 1)) * Math.PI * 2 - Math.PI / 2;
    const r = 260;
    const x = Math.cos(angle) * r;
    const y = Math.sin(angle) * r;
    return { x, y };
  }, []);

  useEffect(() => {
    connect();
    return () => disconnect();
  }, [connect, disconnect]);

  return (
    <div className="flex h-screen w-screen overflow-hidden">
      {/* Dot-grid canvas */}
      <div
        ref={canvasRef}
        className="relative flex-1 bg-bg grid grid-cols-[repeat(auto-fill,20px)] grid-rows-[repeat(auto-fill,20px)]"
        style={{
          backgroundImage:
            "radial-gradient(#272A30 1px, transparent 1px)",
          backgroundSize: "20px 20px",
        }}
      >
        {/* Router hub at center */}
        <RouterHub connected={connected} />

        {/* Patch cables from hub to active nodes */}
        {nodes.map((n, i) => {
          const pos = positionNode(i, nodes.length);
          return (
            n.online && n.model ? (
              <PatchCable
                key={n.id}
                fromX={50}
                fromY={50}
                toX={50 + (pos.x / 520) * 100}
                toY={50 + (pos.y / 520) * 100}
                speed={n.tokensPerSec}
                className="opacity-60"
              />
            ) : null
          );
        })}

        {/* Node cards */}
        {nodes.map((n, i) => {
          const pos = positionNode(i, nodes.length);
          const isSelected = detail === n.id;
          return (
            <NodeCard
              key={n.id}
              node={n}
              x={pos.x}
              y={pos.y}
              selected={isSelected}
              onSelect={() => setDetail(isSelected ? null : n.id)}
              onCommand={sendCommand}
            />
          );
        })}
      </div>

      {detail && (
        <NodeDetail
          node={nodes.find((n) => n.id === detail)!}
          onClose={() => setDetail(null)}
          onCommand={sendCommand!}
        />
      )}

      <CommandDrawer
        gatewayUrl={gatewayUrl}
        nodes={nodes}
        connected={connected}
      />
    </div>
  );
}
