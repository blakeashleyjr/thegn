import { spawn } from "node:child_process";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

// Installed and updated by `thegn mcp wire`; edits to this file are preserved.
const TIMEOUT_MS = 500;

type HookEvent = "stop";

function report(event: HookEvent, cwd: string, session: string, pane: string): void {
  // Outside a thegn session this extension is inert and launches no process.
  const sessionId = process.env.THEGN_SESSION_ID;
  if (!sessionId) return;

  const executable = process.env.THEGN_BIN || "thegn";
  const payload = JSON.stringify({
    cwd,
    message: "",
    session: sessionId || session,
    pane: process.env.THEGN_PANE_ID || pane,
  });
  let child;
  try {
    child = spawn(executable, ["agent", "hook", "pi", event, payload], {
      stdio: "ignore",
      windowsHide: true,
    });
  } catch {
    return;
  }
  const timer = setTimeout(() => child.kill(), TIMEOUT_MS);
  timer.unref();
  child.once("error", () => clearTimeout(timer));
  child.once("exit", () => clearTimeout(timer));
  child.unref();
}

export default function (pi: ExtensionAPI): void {
  pi.on("agent_end", (_event, ctx) => {
    report("stop", ctx.cwd, ctx.sessionManager.getSessionId(), process.env.THEGN_PANE_ID || "");
  });
}
