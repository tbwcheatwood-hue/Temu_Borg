import { useEffect, useRef, useState, useCallback } from "react";
import type { TelemetrySample } from "../lib/types";

const WS_URL =
  import.meta.env.VITE_WS_URL || "ws://127.0.0.1:8080/telemetry";

export function useTelemetry() {
  const [telemetry, setTelemetry] = useState<Record<string, TelemetrySample>>({});
  const [connected, setConnected] = useState(false);
  const [gatewayUrl, setGatewayUrl] = useState("");
  const wsRef = useRef<WebSocket | null>(null);
  const reconnectRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const connect = useCallback(() => {
    if (wsRef.current?.readyState === WebSocket.OPEN) return;
    const ws = new WebSocket(WS_URL);
    wsRef.current = ws;
    ws.onopen = () => {
      setConnected(true);
      if (reconnectRef.current) {
        clearTimeout(reconnectRef.current);
        reconnectRef.current = null;
      }
    };
    ws.onmessage = (ev) => {
      try {
        const msg = JSON.parse(ev.data);
        if (msg.type === "hello") {
          setGatewayUrl(msg.gatewayUrl || "");
        } else if (msg.type === "telemetry") {
          const sample = msg.sample as TelemetrySample;
          setTelemetry((prev) => ({ ...prev, [sample.nodeId]: sample }));
        }
      } catch {
        /* ignore */
      }
    };
    ws.onclose = () => {
      setConnected(false);
      wsRef.current = null;
      reconnectRef.current = setTimeout(connect, 2000);
    };
    ws.onerror = () => {
      setConnected(false);
    };
  }, []);

  const disconnect = useCallback(() => {
    if (reconnectRef.current) clearTimeout(reconnectRef.current);
    wsRef.current?.close();
    setConnected(false);
  }, []);

  const sendCommand = useCallback(
    (cmd: object) => {
      if (wsRef.current?.readyState === WebSocket.OPEN) {
        wsRef.current.send(JSON.stringify(cmd));
      }
    },
    []
  );

  useEffect(() => {
    connect();
    return disconnect;
  }, [connect, disconnect]);

  return { telemetry, connected, gatewayUrl, sendCommand, connect, disconnect };
}
