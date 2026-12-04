import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

const target = process.env.VITE_PROXY_TARGET || "http://127.0.0.1:8080";
// Bind all interfaces by default so Tailscale peers can reach the Vite UI directly.
const host = process.env.VITE_HOST || "0.0.0.0";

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
          if (id.includes("/node_modules/highlight.js/")) {
            return "vendor-hljs";
          }
          if (
            id.includes("/node_modules/react-markdown/") ||
            id.includes("/node_modules/remark-") ||
            id.includes("/node_modules/mdast-") ||
            id.includes("/node_modules/micromark") ||
            id.includes("/node_modules/unist-") ||
            id.includes("/node_modules/hast-") ||
            id.includes("/node_modules/unified/")
          ) {
            return "vendor-markdown";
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
