import { useEffect, useRef } from "react";
import { getApiKey, telemetryUrl } from "./api";

const MAX_BACKOFF_MS = 30_000;

/**
 * Keeps one telemetry socket open. A drop waits 1s, then 2s, 4s, … up to 30s
 * before the next attempt. Unmount clears the timer and does not reconnect.
 */
export function useTelemetrySocket(
  onMessage: (data: string) => void,
  sessionKey: string,
  enabled = true,
): void {
  const onMessageRef = useRef(onMessage);
  onMessageRef.current = onMessage;
  const url = telemetryUrl();

  useEffect(() => {
    if (!enabled) return;
    let socket: WebSocket | null = null;
    let timer: number | undefined;
    let attempt = 0;
    let closed = false;

    const connect = () => {
      if (closed) return;
      const ws = new WebSocket(url);
      socket = ws;
      ws.onopen = () => {
        attempt = 0;
        const key = getApiKey();
        if (key) ws.send(JSON.stringify({ api_key: key }));
      };
      ws.onmessage = (event) => {
        if (typeof event.data === "string") onMessageRef.current(event.data);
      };
      ws.onclose = () => {
        if (closed) return;
        const delay = Math.min(1_000 * 2 ** attempt, MAX_BACKOFF_MS);
        attempt = Math.min(attempt + 1, 5);
        timer = window.setTimeout(connect, delay);
      };
    };

    connect();
    return () => {
      closed = true;
      if (timer !== undefined) window.clearTimeout(timer);
      socket?.close();
    };
  }, [sessionKey, url, enabled]);
}
