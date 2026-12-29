// Nota for omp: appends `nota rules` once per context window and shows the human a quiet
// reminder at the start of new interactive sessions. Resolves `nota` from PATH so it works
// identically on macOS, NixOS, and inside Linux temenos sandboxes.
import { execFile } from "node:child_process";
import type { ExtensionAPI, ExtensionContext } from "@oh-my-pi/pi-coding-agent";

const isOff = process.env.NOTA_DISABLE === "1" || process.env.MEMO_DISABLE === "1";

let hasWarned = false;

function run(ctx: ExtensionContext, ...args: string[]): Promise<string> {
  const { promise, resolve } = Promise.withResolvers<string>();
  const cwd = "cwd" in ctx && typeof ctx.cwd === "string" ? ctx.cwd : undefined;
  execFile("nota", args, { cwd, timeout: 2_000 }, (error, stdout, stderr) => {
    if (error && ctx.hasUI && !hasWarned) {
      hasWarned = true;
      const reason = stderr.trim().split("\n")[0] || error.message;
      ctx.ui.notify(`Nota isn't working: ${reason}`, "warning");
    }
    resolve(error ? "" : stdout.trim());
  });
  return promise;
}

export default function nota(pi: ExtensionAPI) {
  if (isOff) return;

  // Kept for the whole context window so the prompt prefix stays cacheable.
  let rules: Promise<string> | undefined;
  const forget = () => {
    rules = undefined;
  };
  pi.on("session_start", forget);
  pi.on("session_switch", forget);
  pi.on("session_compact", forget);
  pi.on("session_clear", forget);

  // Human-only; never enters the agent's context.
  const remind = async (ctx: ExtensionContext) => {
    if (!ctx.hasUI || ctx.agent.kind !== "main") return;
    const reminder = await run(ctx, "reminder");
    if (reminder) ctx.ui.notify(reminder, "info");
  };
  pi.on("session_start", (_event, ctx) => {
    const isNew = !ctx.sessionManager.getBranch().some((entry) => entry.type === "message");
    return isNew ? remind(ctx) : undefined;
  });
  pi.on("session_switch", (event, ctx) => {
    if (event.reason === "new") void remind(ctx);
  });

  pi.on("before_agent_start", async (event, ctx) => {
    const isSubagent = ctx.agent.kind === "sub";
    if ((!ctx.hasUI && !isSubagent) || event.reason === "revive") return undefined;
    rules ??= run(ctx, "rules", ...(isSubagent ? ["--subagent"] : []));
    const text = await rules;
    return text ? { systemPrompt: [...event.systemPrompt, text] } : undefined;
  });
}
