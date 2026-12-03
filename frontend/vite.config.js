import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

const target = process.env.VITE_PROXY_TARGET || "http://127.0.0.1:8080";
// Windows keeps IPv6 sockets in their own stack, so "::" does not accept
// 127.0.0.1 there. Linux accepts both families on one "::" socket.
const host = process.env.VITE_HOST || (process.platform === "win32" ? "127.0.0.1" : "::");

export default defineConfig({
  plugins: [react()],
  build: {
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (!id.includes("node_modules")) return;
          if (
            id.includes("/node_modules/react/") ||
            id.includes("/node_modules/react-dom/") ||
            id.includes("/node_modules/scheduler/")
          ) {
            return "vendor-react";
          }
          if (
            id.includes("/node_modules/@codemirror/") ||
            id.includes("/node_modules/@lezer/") ||
            id.includes("/node_modules/codemirror/") ||
            id.includes("/node_modules/style-mod/") ||
            id.includes("/node_modules/w3c-keyname/") ||
            id.includes("/node_modules/crelt/")
          ) {
            return "vendor-codemirror";
          }
          if (id.includes("/node_modules/xterm/") || id.includes("/node_modules/@xterm/")) {
            return "vendor-xterm";
          }
        },
      },
    },
  },
  server: {
    host,
    port: 5173,
    strictPort: true,
    proxy: {
      "/v1": { target, changeOrigin: true },
      "/api": { target, ws: true, changeOrigin: true },
      "/health": { target, changeOrigin: true },
      "/orchestrator": { target, changeOrigin: true },
      "/telemetry": { target, ws: true, changeOrigin: true },
    },
  },
});
