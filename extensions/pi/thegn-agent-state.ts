import { spawn } from "node:child_process";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

// Installed and updated by `thegn mcp wire`; edits to this file are preserved.
const TIMEOUT_MS = 500;
type HookEvent = "start" | "stop" | "attention" | "failure";

function classifyFailure(value: unknown): string | undefined {
  const text = (typeof value === "string" ? value : JSON.stringify(value ?? "")) || "";
  const lower = text.toLowerCase();
  if (/insufficient_quota|quota exceeded|out of credits|weekly limit|usage limit/.test(lower)) return "quota";
  if (/rate_limit_exceeded|rate limit exceeded|too many requests|http 429/.test(lower)) return "rate_limit";
  if (/token expired|authentication token has expired|unauthorized|invalid api key|please log in again/.test(lower)) return "auth_expired";
  if (/model not found|model unavailable|unknown model|model does not exist/.test(lower)) return "model_unavailable";
  return undefined;
}

function report(event: HookEvent, cwd: string, session: string, message = ""): void {
  const sessionId = process.env.THEGN_SESSION_ID;
  if (!sessionId) return;

  const executable = process.env.THEGN_BIN || "thegn";
  const payload = JSON.stringify({
    cwd,
    message,
    session: sessionId || session,
    pane: process.env.THEGN_PANE_ID || sessionId,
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
  // Do not register callbacks or inspect pi's session context outside a thegn pane.
  if (!process.env.THEGN_SESSION_ID) return;
  const cwd = process.cwd();
  const session = process.env.THEGN_SESSION_ID;
  pi.on("agent_start", () => report("start", cwd, session));
  pi.on("ui_prompt_start", (event) => report("attention", cwd, session, event.title || ""));
  pi.on("ui_prompt_end", () => report("start", cwd, session));
  pi.on("agent_settled", () => report("stop", cwd, session));
  pi.on("provider_stream_event", (event, ctx) => {
    const failure = classifyFailure(event.data);
    if (failure) report("failure", cwd, session, `${failure}:${ctx.model?.provider || "pi"}`);
  });
}
