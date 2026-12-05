import test from "node:test";
import assert from "node:assert/strict";
import {
  Osc133Tracker,
  parseFileLinks,
  normalizeWorkspacePath,
  extractShellCommand,
  buildNodeHttpBase,
  buildNodeTerminalWsUrl,
  type TerminalNodeTarget,
} from "../src/lib/terminalHelpers.ts";

test("Osc133Tracker extracts command, output, and exit code across chunk boundaries", () => {
  const tracker = new Osc133Tracker();

  assert.deepEqual(tracker.feed("\x1b]133;A\x07user@host:~$ \x1b]133;B"), []);
  assert.deepEqual(tracker.feed("\x07cargo test --li"), []);
  assert.deepEqual(
    tracker.feed("b\r\n\x1b]133;C\x07\x1b[31merror[E0425]\x1b[0m: cannot find value `x`\r\n"),
    [],
  );
  const done = tracker.feed("\x1b]133;D;101\x1b\\");

  assert.equal(done.length, 1);
  assert.equal(done[0].exitCode, 101);
  assert.equal(done[0].command, "cargo test --lib");
  assert.equal(done[0].output, "error[E0425]: cannot find value `x`");
  assert.equal(tracker.lastCompleted?.exitCode, 101);
});

test("Osc133Tracker handles split charset escapes, bare CR progress overwrites, and 16KB cap", () => {
  const tracker = new Osc133Tracker();
  tracker.feed("\x1b]133;A\x07$ \x1b]133;B\x07\x1b(");
  tracker.feed("Bcargo build\r\n\x1b]133;C\x07");
  tracker.feed("Compiling step 1\rCompiling step 2\r\n");
  tracker.feed("X".repeat(20 * 1024));
  const done = tracker.feed("\x1b]133;D;2\x9c");

  assert.equal(done.length, 1);
  assert.equal(done[0].command, "cargo build");
  assert.equal(done[0].exitCode, 2);
  assert.ok(!done[0].output.includes("Compiling step 1"));
  assert.ok(done[0].output.length <= 16 * 1024);

  tracker.reset();
  assert.equal(tracker.lastCompleted, null);
});

test("Osc133Tracker handles zero exit code and subsequent commands", () => {
  const tracker = new Osc133Tracker();
  const events = tracker.feed(
    "\x1b]133;A\x07$ \x1b]133;B\x07ls -la\r\n\x1b]133;C\x07total 4\r\n\x1b]133;D;0\x07",
  );
  assert.equal(events.length, 1);
  assert.equal(events[0].exitCode, 0);
  assert.equal(events[0].command, "ls -la");
  assert.equal(events[0].output, "total 4");
});

test("parseFileLinks extracts Unix and Windows paths and skips URLs", () => {
  const rustLine = " --> daemon/src/ide/terminal.rs:142:9";
  const rustLinks = parseFileLinks(rustLine);
  assert.equal(rustLinks.length, 1);
  assert.equal(rustLinks[0].path, "daemon/src/ide/terminal.rs");
  assert.equal(rustLinks[0].line, 142);
  assert.equal(rustLinks[0].column, 9);

  const tsLine = "src/components/App.tsx(88,12): error TS2304";
  const tsLinks = parseFileLinks(tsLine);
  assert.equal(tsLinks.length, 1);
  assert.equal(tsLinks[0].path, "src/components/App.tsx");
  assert.equal(tsLinks[0].line, 88);
  assert.equal(tsLinks[0].column, 12);

  const winLine = String.raw`error in C:\Users\dev\repo\daemon\src\Main.RS:42:7`;
  const winLinks = parseFileLinks(winLine);
  assert.equal(winLinks.length, 1);
  assert.equal(winLinks[0].path, String.raw`C:\Users\dev\repo\daemon\src\Main.RS`);
  assert.equal(winLinks[0].line, 42);
  assert.equal(winLinks[0].column, 7);

  const pyLine = '  File "scripts/qualify_agent.py", line 57, in main';
  const pyLinks = parseFileLinks(pyLine);
  assert.equal(pyLinks.length, 1);
  assert.equal(pyLinks[0].path, "scripts/qualify_agent.py");
  assert.equal(pyLinks[0].line, 57);

  const urlLine =
    "Check http://127.0.0.1:8080/src/index.html:10 https://example.com/app.ts:12 ws://100.64.0.1:8080/a.rs:3 file:///tmp/a.rs:9 and time 12:34:56";
  assert.deepEqual(parseFileLinks(urlLine), []);
});

test("normalizeWorkspacePath resolves Unix and Windows workspace paths", () => {
  const files = ["daemon/src/ide/terminal.rs", "frontend/src/App.tsx"];
  assert.equal(
    normalizeWorkspacePath("/home/user/repo/daemon/src/ide/terminal.rs", files),
    "daemon/src/ide/terminal.rs",
  );
  assert.equal(
    normalizeWorkspacePath(String.raw`C:\Users\dev\repo\daemon\src\ide\terminal.rs`, files),
    "daemon/src/ide/terminal.rs",
  );
  assert.equal(normalizeWorkspacePath("./frontend/src/App.tsx", files), "frontend/src/App.tsx");
});

test("extractShellCommand strips markdown fences, backticks, prompt prefixes, and control chars", () => {
  assert.equal(extractShellCommand("```bash\n$ git status -sb\n```\n"), "git status -sb");
  assert.equal(
    extractShellCommand("```powershell\nPS> Get-Process | Sort-Object CPU -Descending\r\n```"),
    "Get-Process | Sort-Object CPU -Descending",
  );
  assert.equal(extractShellCommand("`cargo test --lib`\r\n"), "cargo test --lib");
  assert.equal(extractShellCommand("ls -la\x00\x1b\r\n"), "ls -la");
});

test("buildNodeTerminalWsUrl and buildNodeHttpBase handle Tailscale CGNAT and MagicDNS schemes", () => {
  const remoteIp: TerminalNodeTarget = {
    nodeId: "abc",
    name: "win-gpu",
    hostname: "win-gpu",
    os: "windows",
    address: "100.64.0.12",
    apiPort: 8080,
    isLocal: false,
    online: true,
    roles: ["coder"],
  };
  assert.equal(
    buildNodeHttpBase(remoteIp, "", "https://ui.example.ts.net"),
    "http://100.64.0.12:8080",
  );
  assert.equal(
    buildNodeTerminalWsUrl(remoteIp, {
      sessionId: "s-1",
      lastSeq: 42,
      currentOrigin: "https://ui.example.ts.net",
    }),
    "ws://100.64.0.12:8080/api/terminal/ws?session_id=s-1&last_seq=42",
  );

  const magicDns: TerminalNodeTarget = {
    ...remoteIp,
    address: "win-gpu.tail123.ts.net",
  };
  assert.equal(
    buildNodeTerminalWsUrl(magicDns, {
      sessionId: "s-2",
      currentOrigin: "https://coord.tail123.ts.net",
    }),
    "wss://win-gpu.tail123.ts.net:8080/api/terminal/ws?session_id=s-2",
  );
});
