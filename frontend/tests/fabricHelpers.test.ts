// Fabric v2 helpers: thermal/power badges, pooled VRAM labels, TTFT/TPOT
// readouts and trace-waterfall geometry. Pure functions only, no DOM.
import test from "node:test";
import assert from "node:assert/strict";
import {
  formatSpanMs,
  formatWatts,
  latencyBadge,
  pooledVramLabel,
  thermalBadgeLabel,
  thermalBadgeLevel,
  traceStatusTone,
  waterfallRows,
  THERMAL_HOT_C,
} from "../src/lib/topologyHelpers.ts";

test("thermalBadgeLevel prefers a driver throttle flag over temperature", () => {
  assert.equal(thermalBadgeLevel(null), "ok");
  assert.equal(thermalBadgeLevel({ temperature_c: null }), "ok");
  assert.equal(thermalBadgeLevel({ temperature_c: THERMAL_HOT_C - 1 }), "ok");
  assert.equal(thermalBadgeLevel({ temperature_c: THERMAL_HOT_C }), "hot");
  assert.equal(
    thermalBadgeLevel({ temperature_c: 60, thermally_throttled: true }),
    "throttled",
  );
  assert.equal(
    thermalBadgeLevel({ temperature_c: 95, thermally_throttled: true }),
    "throttled",
  );
});

test("thermalBadgeLabel never invents a temperature", () => {
  assert.equal(thermalBadgeLabel(null), "OK");
  assert.equal(thermalBadgeLabel({ temperature_c: null }), "OK");
  assert.equal(thermalBadgeLabel({ temperature_c: 91.4 }), "HOT 91°C");
  assert.equal(thermalBadgeLabel({ thermally_throttled: true }), "THROTTLE");
});

test("formatWatts renders draw/limit only from real numbers", () => {
  assert.equal(formatWatts(null), "—");
  assert.equal(formatWatts({ power_watts: null }), "—");
  assert.equal(formatWatts({ power_watts: 211.6 }), "212 W");
  assert.equal(formatWatts({ power_watts: 211.6, power_limit_watts: 350 }), "212/350 W");
  assert.equal(formatWatts({ power_watts: 100, power_limit_watts: 0 }), "100 W");
  assert.equal(formatWatts({ power_watts: -1, power_limit_watts: 350 }), "—");
});

test("pooledVramLabel formats gibibytes and hides an empty pool", () => {
  assert.equal(pooledVramLabel(null), "—");
  assert.equal(pooledVramLabel(0), "—");
  assert.equal(pooledVramLabel(24 * 1024 ** 3), "24.0 GB");
  assert.equal(pooledVramLabel(1.5 * 1024 ** 3), "1.5 GB");
});

test("formatSpanMs switches units and marks sub-millisecond spans", () => {
  assert.equal(formatSpanMs(null), "—");
  assert.equal(formatSpanMs(0.2), "<1ms");
  assert.equal(formatSpanMs(18), "18ms");
  assert.equal(formatSpanMs(1234), "1.23s");
});

test("latencyBadge joins measured TTFT and TPOT only", () => {
  assert.equal(latencyBadge(null, null), null);
  assert.equal(latencyBadge(undefined, undefined), null);
  assert.equal(latencyBadge(120, null), "TTFT 120ms");
  assert.equal(latencyBadge(null, 18.4), "TPOT 18ms");
  assert.equal(latencyBadge(120, 18), "TTFT 120ms · TPOT 18ms");
});

test("traceStatusTone maps daemon statuses to the four tones", () => {
  assert.equal(traceStatusTone("ok"), "ok");
  assert.equal(traceStatusTone("SUCCESS"), "ok");
  assert.equal(traceStatusTone("error"), "error");
  assert.equal(traceStatusTone("failed"), "error");
  assert.equal(traceStatusTone("cancelled"), "warn");
  assert.equal(traceStatusTone("running"), "warn");
  assert.equal(traceStatusTone(null), "muted");
  assert.equal(traceStatusTone("weird"), "muted");
});

test("waterfallRows offsets spans against the trace duration", () => {
  const rows = waterfallRows([
    { span_id: "root", parent_span_id: null, start_ms: 0, duration_ms: 100 },
    { span_id: "a", parent_span_id: "root", start_ms: 20, duration_ms: 40 },
    { span_id: "b", parent_span_id: "a", start_ms: 30, duration_ms: 10 },
  ]);
  assert.equal(rows.length, 3);
  assert.equal(rows[0].leftPercent, 0);
  assert.equal(rows[0].widthPercent, 100);
  assert.equal(rows[0].depth, 0);
  assert.equal(rows[1].leftPercent, 20);
  assert.equal(rows[1].widthPercent, 40);
  assert.equal(rows[1].depth, 1);
  assert.equal(rows[2].depth, 2);
});

test("waterfallRows keeps a zero-duration span visible and clamps to 100%", () => {
  const rows = waterfallRows([
    { span_id: "root", parent_span_id: null, start_ms: 0, duration_ms: 10 },
    { span_id: "fast", parent_span_id: "root", start_ms: 10, duration_ms: 0 },
  ]);
  assert.ok(rows[1].widthPercent > 0);
  assert.ok(rows[1].leftPercent <= 100);
  assert.ok(rows[1].leftPercent + rows[1].widthPercent <= 100);

  const empty = waterfallRows([]);
  assert.deepEqual(empty, []);
});

test("waterfallRows stops walking a parent cycle", () => {
  const rows = waterfallRows([
    { span_id: "x", parent_span_id: "y", start_ms: 0, duration_ms: 5 },
    { span_id: "y", parent_span_id: "x", start_ms: 0, duration_ms: 5 },
  ]);
  assert.ok(rows.every((row) => Number.isFinite(row.depth)));
  assert.ok(rows.every((row) => row.depth <= 12));
});
