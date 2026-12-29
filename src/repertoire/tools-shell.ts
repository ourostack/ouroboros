import { exec, execFile, spawn, type ChildProcess, type SpawnOptions } from "child_process";
import { randomBytes } from "crypto";
import * as fs from "fs";
import * as path from "path";
import { spawnBackgroundShell, getShellSession, listShellSessions, tailShellSession, detectDestructivePatterns, type ShellSessionOwner } from "./shell-sessions";
import { getAgentName, getAgentRoot, loadAgentConfig } from "../heart/identity";
import { emitNervesEvent } from "../nerves/runtime";
import type { ToolContext, ToolDefinition } from "./tools-base";
import { habitCommandStarted } from "./habit-commands";
import { turnEnv } from "./mcp-write-guard";
import { commandIsKept, commandStarted, commandsHaveEnded } from "./running-commands";
import { endWithUs, groupRemains, stopProcessTree } from "./stop-process-tree";
import { withCode } from "./tool-error-code";
import { valueHider } from "./hidden-values";
import { assertRelationshipToolOwner } from "./tool-arguments";
import { TOOL_MAX_CHARS, TOOL_MAX_LINES, cutNotice } from "./tool-limits";

const MAX_BUFFER = 16 * 1024 * 1024

/** The agent's home, or the process directory for a legacy caller that has no agent. */
function shellHome(ctx?: ToolContext): string {
  try {
    return ctx?.agentRoot ?? getAgentRoot()
  } catch {
    return process.cwd()
  }
}

type ShellFailure = { code?: unknown; signal?: unknown; killed?: boolean; stopError?: string }
type ShellCallback = (error: (Error & ShellFailure) | null, stdout: string, stderr: string) => void

// 10 s: Claude 2026-12-27, so a stuck taskkill can't hold the chat; guess, not measured
const TASKKILL_MS = 10_000

// exec can't create a private process group. Killing just its shell leaves children running with the pipes open.
function runTurnCommand(command: string, cwd: string, env: NodeJS.ProcessEnv, timeout: number, signal: AbortSignal, habit: { agent: string; name: string } | undefined, finish: ShellCallback): void {
  if (signal.aborted || commandsHaveEnded()) {
    finish(Object.assign(new Error(), { code: "ABORT_ERR" }), "", "")
    return
  }
  const grouped = process.platform !== "win32"
  // A shell around the command's own leads the group. Leading it, a bare `setsid program` would have to fork to get its
  // session, and end, which leaves nothing to trace the program by.
  const options = { cwd, env, detached: grouped, stdio: ["ignore", "pipe", "pipe"] } satisfies SpawnOptions
  const child: ChildProcess = grouped
    ? spawn("/bin/sh", ["-c", '/bin/sh -c "$1"; exit $?', "sh", command], options)
    : spawn(command, { ...options, shell: true })
  const ended = grouped && child.pid ? endWithUs(child.pid) : undefined
  let failure: (Error & ShellFailure) | undefined
  let orphaned = false
  const shellEnded = () => child.exitCode !== null || child.signalCode !== null
  child.once("error", (error) => {
    failure = error
    // Out of file descriptors, Node gives a child that has no pipes and never closes.
    if (!child.stdout) closed(null, null)
  })
  child.once("exit", () => {
    orphaned = grouped && !groupRemains(child.pid!)
    if (orphaned) ended?.()
  })
  /** Ends the call without waiting for the pipes, which something that got away may hold open. */
  const settle = () => {
    child.stdout?.destroy()
    child.stderr?.destroy()
    child.unref()
    closed(null, null)
  }
  const stopFailed = (cause: unknown) => {
    failure!.stopError = String(cause)
    settle()
  }
  const stop = (code: "ABORT_ERR" | "ETIMEDOUT" | "ERR_CHILD_PROCESS_STDIO_MAXBUFFER") => {
    const pid = child.pid
    // Only the first cause counts. In particular, never signal 0 (our group) or -1 (all processes).
    if (failure || !pid || pid <= 1) return
    child.off("close", closed)
    failure = Object.assign(new Error(), { code, killed: true, signal: "SIGTERM" })
    if (!grouped) {
      // taskkill needs a live parent, not a PID that Windows may already have reused.
      if (shellEnded()) return stopFailed("the shell has already exited")
      const taskkill = path.win32.join(process.env.SystemRoot ?? "C:\\Windows", "System32", "taskkill.exe")
      execFile(taskkill, ["/PID", String(pid), "/T", "/F"], { windowsHide: true, timeout: TASKKILL_MS }, (error) => {
        if (error && !shellEnded()) return stopFailed(error)
        settle()
      })
      return
    }
    // With the shell and its group both gone, its number may already be another program's.
    if (orphaned || (shellEnded() && !groupRemains(pid))) return stopFailed("the shell has already exited, but something it started still holds its output open")
    stopProcessTree(pid).then(settle, stopFailed)
  }
  const cancel = () => { if (!child.pid || !commandIsKept(child.pid)) stop("ABORT_ERR") }
  const end = () => stop("ABORT_ERR")
  const over = !child.pid ? undefined : habit && grouped ? habitCommandStarted(habit.agent, habit.name, child.pid, end) : commandStarted(child.pid, end)
  const timer = timeout === 0 ? undefined : setTimeout(() => stop("ETIMEDOUT"), timeout)
  signal.addEventListener("abort", cancel, { once: true })
  const collect = (stream: NodeJS.ReadableStream | null) => {
    const chunks: Buffer[] = []
    let bytes = 0
    stream?.on("data", (chunk: Buffer) => {
      if (failure) return
      const remaining = MAX_BUFFER - bytes
      chunks.push(chunk.subarray(0, remaining))
      bytes += chunk.length
      if (bytes > MAX_BUFFER) stop("ERR_CHILD_PROCESS_STDIO_MAXBUFFER")
    })
    return () => Buffer.concat(chunks).toString("utf8")
  }
  const stdout = collect(child.stdout)
  const stderr = collect(child.stderr)
  function closed(code: number | null, exitSignal: NodeJS.Signals | null) {
    clearTimeout(timer)
    ended?.()
    signal.removeEventListener("abort", cancel)
    if (code !== 0) failure ??= Object.assign(new Error(), { code, signal: exitSignal })
    over?.(!failure?.stopError)
    finish(failure ?? null, stdout(), stderr())
  }
  child.once("close", closed)
}

/** A failed command as one result: how it ended, then stdout and stderr, each only when it printed something. */
export function shellFailureText(error: ShellFailure, timeout: number, stdout: string, stderr: string): string {
  // The code goes on the first line, so it survives when a long failure is cut to fit.
  let ended: string
  if (error.stopError) {
    const why = error.code === "ABORT_ERR" ? "the turn was cancelled" : error.code === "ETIMEDOUT" ? `the command ran past ${timeout} ms` : "the command exceeded the output buffer"
    ended = withCode(`${why}, but could not stop the command: ${error.stopError}; check whether it is still running`, "command-failed")
  } else if (error.code === "ABORT_ERR") {
    ended = withCode(error.killed ? "the command was stopped because the turn was cancelled" : "the command did not start because the turn was cancelled", "command-cancelled")
  } else if (error.code === "ERR_CHILD_PROCESS_STDIO_MAXBUFFER") {
    ended = withCode("the command exceeded the output buffer; narrow its output before running it again", "command-failed")
  } else if (error.killed && error.signal) {
    ended = withCode(`the command was stopped after ${timeout} ms (${String(error.signal)}); pass a larger timeout_ms or background: true for long work`, "command-timed-out")
  } else {
    ended = typeof error.code === "number" ? withCode(`the command exited with code ${error.code}`, "command-failed") : withCode(`the command could not start: ${String(error.code ?? "unknown error")}`, "command-not-started")
  }
  const parts = [ended]
  if (stdout.trim()) parts.push(`stdout:\n${stdout.trimEnd()}`)
  if (stderr.trim()) parts.push(`stderr:\n${stderr.trimEnd()}`)
  if (!stdout.trim() && !stderr.trim()) parts.push("it printed nothing")
  return parts.join("\n")
}

/** Keep the tail and save the whole output under the home's state/tool-output folder when cut. */
function tailWithNotice(output: string, home: string): string {
  const body = output.endsWith("\n") ? output.slice(0, -1) : output
  const lines = body.split("\n")
  let tail = lines.slice(-TOOL_MAX_LINES).join("\n")
  if (tail.length > TOOL_MAX_CHARS) {
    tail = tail.slice(tail.length - TOOL_MAX_CHARS)
    const firstBreak = tail.indexOf("\n")
    if (firstBreak >= 0) tail = tail.slice(firstBreak + 1)
  }
  if (tail.length === body.length) return output
  const dir = path.join(home, "state", "tool-output")
  const file = path.join(dir, `${Date.now()}-${randomBytes(3).toString("hex")}.txt`)
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(file, output, { mode: 0o600 })
  const shown = tail.split("\n").length
  return `${cutNotice("shell", `[output cut to its last ${shown} of ${lines.length} lines; full output saved to ${file}; read_file it with an offset]`, { file })}\n${tail}`
}

function shellOwner(ctx?: ToolContext): ShellSessionOwner {
  assertRelationshipToolOwner(ctx)
  const agentName = ctx?.agentName ?? getAgentName()
  return { agentName, agentRoot: ctx?.agentRoot ?? getAgentRoot(agentName) }
}

export const shellToolDefinitions: ToolDefinition[] = [
  {
    tool: {
      type: "function",
      function: {
        name: "shell",
        description: "Run a shell command in your home, or in cwd when you pass one; cd does not persist between calls, and a failed command comes back with how it ended, its stdout and its stderr. Keeps the last 2000 lines or 30,000 characters of output and saves the full output to a file it names when it cuts.",
        parameters: {
          type: "object",
          properties: {
            command: { type: "string" },
            cwd: { type: "string", description: "folder to run the command in, relative to your home or absolute (defaults to your home)" },
            timeout_ms: {
              type: "number",
              description: "Timeout in milliseconds. Default: 30000. Max: 600000.",
            },
            background: {
              type: "boolean",
              description: "Run in background and return immediately with a process ID. Cancelling the turn stops foreground commands only; Ouro stopping or restarting ends background ones too, so start again what you still need. Records belong to the initiating agent and live only in process memory. Use separately authorized shell_status/shell_tail calls to monitor. Revocation does not kill a started process.",
            },
          },
          required: ["command"],
          additionalProperties: false,
        },
      },
    },
    approvalPolicy: (args) => {
      const command = typeof args.command === "string" ? args.command.trim().split(/\s+/) : []
      if (command[0] === "docker" && command[1] === "restart" && command.length > 2) {
        return {
          kind: "required",
          policyId: "shell.docker-lifecycle.v1",
          actionClass: "service-control",
          requiresSoleCall: true,
        }
      }
      return { kind: "not_required" }
    },
    handler: async (a, ctx) => {
      assertRelationshipToolOwner(ctx)
      // Destructive pattern detection (friction, not a block)
      const destructivePatterns = detectDestructivePatterns(a.command)
      if (destructivePatterns.length > 0) {
        emitNervesEvent({
          level: "warn",
          event: "tool.shell.destructive_detected",
          component: "tools",
          message: `destructive pattern detected: ${destructivePatterns.join(", ")}`,
          meta: { command: a.command, patterns: destructivePatterns },
        })
      }

      // A cwd starts from home when relative, the way the file tools' paths do; a folder that isn't there is said plainly.
      const runIn = a.cwd ? path.resolve(shellHome(ctx), a.cwd) : undefined
      if (runIn !== undefined && !fs.statSync(runIn, { throwIfNoEntry: false })?.isDirectory()) {
        emitNervesEvent({ component: "tools", event: "tool.shell_cwd_missing", message: "a shell call named a cwd that is not a folder", meta: { relative: !path.isAbsolute(a.cwd) } })
        return withCode(`error: no folder at ${runIn}${path.isAbsolute(a.cwd) ? "" : ` (from the relative cwd ${a.cwd})`}`, "not-found")
      }

      // Background mode: spawn and return immediately
      if ((a as { background?: boolean }).background === true) {
        const session = spawnBackgroundShell(a.command, shellOwner(ctx), turnEnv(ctx), runIn)
        return JSON.stringify({ id: session.id, command: session.command, status: session.status })
      }

      const MAX_TIMEOUT = 600000
      const requestedTimeout = Number(a.timeout_ms) || 0
      let configDefault = 30000
      const owner = ctx?.agentName !== undefined || ctx?.agentRoot !== undefined ? shellOwner(ctx) : undefined
      try {
        configDefault = loadAgentConfig(owner).shell?.defaultTimeout ?? 30000
      } catch (error) {
        if (owner) throw error
        emitNervesEvent({
          level: "warn", component: "tools", event: "tool.shell_config_unavailable",
          message: "legacy shell caller has no configuration; using the default timeout",
          meta: { fallbackTimeout: configDefault },
        })
      }
      const baseTimeout = requestedTimeout > 0 ? requestedTimeout : configDefault
      const timeout = Math.min(baseTimeout, MAX_TIMEOUT)
      const home = shellHome(ctx)
      const hider = valueHider(ctx)
      const env = turnEnv(ctx, timeout)
      const raw = await new Promise<string>((resolve, reject) => {
        const finish: ShellCallback = (error, stdout, stderr) => {
          if (error) {
            // A failing command's output gets the same tail cap and saved file, and the agent sees all of it: how it ended,
            // what it printed and what it complained about. Node's own message keeps only stderr.
            hider.reread()
            const out = tailWithNotice(hider.hide(stdout), home)
            const err = tailWithNotice(hider.hide(stderr), home)
            error.message = shellFailureText(error, timeout, out, err)
            emitNervesEvent({ level: "info", component: "tools", event: "tool.shell_failed", message: "a shell command failed; its exit, stdout and stderr go back to the agent", meta: { code: typeof error.code === "number" ? error.code : null, killed: Boolean(error.killed) } })
            reject(Object.assign(error, { stdout: out, stderr: err }))
          }
          else resolve(stdout)
        }
        const habitName = ctx?.habitSession?.habitName
        const habit = habitName ? { agent: ctx!.agentName ?? getAgentName(), name: habitName } : undefined
        // A turn nobody can cancel still ends with this process.
        const signal = ctx?.signal ?? (ctx ? new AbortController().signal : undefined)
        if (signal) return runTurnCommand(a.command, runIn ?? home, env, timeout, signal, habit, finish)
        const child = exec(a.command, { encoding: "utf-8", timeout, cwd: runIn ?? home, env, maxBuffer: MAX_BUFFER }, finish)
        child.stdin?.end()
      })

      // Hidden before the output is cut and saved: a cut could split a key, and read_file opens the saved copy later.
      const output = tailWithNotice(hider.reread().hide(raw), home)
      if (destructivePatterns.length > 0) {
        return `${output}\n\n--- destructive pattern detected: ${destructivePatterns.join(", ")} ---`
      }
      return output
    },
    summaryKeys: ["command"],
    ax: { id: "tool:shell", eager: true, group: "turn-shell", when: "Pick this to run a program or script in your home; for plain file reads and searches, read_file, grep and glob are safer.", effect: "consequential", approvalSource: "https://github.com/ourostack/ouroboros/pull/894", confirm: "Run this command? <arguments>", errors: [
      { code: "command-failed", means: "The command failed, printed too much, or could not be stopped; its stdout and stderr follow the first line.", fix: "Read the failure and check whether the command is still running before retrying." },
      { code: "command-cancelled", means: "The turn was cancelled before the command could start or finish.", fix: "Check for partial changes before running it again, and only retry if the person still wants it." },
      { code: "command-timed-out", means: "The command ran past its timeout and was stopped; whatever it printed follows.", fix: "Run it again with a larger timeout_ms, at most 600000, or with background: true and watch it with shell_status." },
      { code: "not-found", means: "cwd names no folder; the result gives the absolute path tried.", fix: "Pass cwd as a folder that exists, relative to your home or absolute." },
      { code: "command-not-started", means: "The shell couldn't start the command at all, so nothing ran.", fix: "Check the program's name and that it is installed, then run it again." },
      { code: "guardrail-blocked", means: "The line writes to a protected path, names the sync key's folder, or runs a command this person isn't trusted for.", fix: "Change the command so it stays off protected paths, or run it from a chat with your owner." },
      { code: "orientation-hold", means: "This turn is on a correction hold and the command changes things, so it waits.", fix: "Call orientation_get, settle what the person meant, then run the command if it is still right." },
    ] },
  },
  {
    tool: {
      type: "function",
      function: {
        name: "shell_status",
        description: "Check separately authorized status of background shell processes owned by this agent. Omit id to list this agent's records. Records live only in process memory; when Ouro stops or restarts, the processes end and their records go, and revoked access does not kill a started process.",
        parameters: {
          type: "object",
          properties: {
            id: { type: "string", description: "Background shell process ID" },
          },
        },
      },
    },
    handler: (a, ctx) => {
      if (!a.id) {
        return JSON.stringify(listShellSessions(shellOwner(ctx)))
      }
      const session = getShellSession(a.id, shellOwner(ctx))
      if (!session) return withCode(`process not found: ${a.id}`, "process-not-found")
      return JSON.stringify(session)
    },
    summaryKeys: ["id"],
    riskProfile: { mutates: "none", risk: "low" },
    ax: { id: "tool:shell_status", group: "turn-shell", when: "Pick this to learn whether a background shell you started is still running or how it ended; shell_tail shows its output.", effect: "read", idempotent: true, errors: [
      { code: "process-not-found", means: "No background shell with that id belongs to you; they end, and are forgotten, when Ouro stops or restarts.", fix: "Call shell_status with no id to list yours, or start the command again." },
      { code: "invalid-arguments", means: "id isn't text.", fix: "Call shell_status again with the id shell returned, or with no id to list them." },
    ] },
  },
  {
    tool: {
      type: "function",
      function: {
        name: "shell_tail",
        description: "Show recent output from a background shell process owned by this agent. Access is reauthorized on each call. Revocation does not kill a started process, and when Ouro stops or restarts the process ends and its record goes.",
        parameters: {
          type: "object",
          properties: {
            id: { type: "string", description: "Background shell process ID" },
          },
          required: ["id"],
        },
      },
    },
    handler: (a, ctx) => {
      /* v8 ignore next -- schema requires id, defensive guard @preserve */
      if (!a.id) return "id is required"
      const output = tailShellSession(a.id, shellOwner(ctx))
      if (output === undefined) return withCode(`process not found: ${a.id}`, "process-not-found")
      return output || "(no output yet)"
    },
    summaryKeys: ["id"],
    riskProfile: { mutates: "none", risk: "low" },
    ax: { id: "tool:shell_tail", group: "turn-shell", when: "Pick this to read the latest lines a background shell you started has printed; shell_status says only whether it still runs.", effect: "read", idempotent: true, errors: [
      { code: "process-not-found", means: "That id names no background shell of yours, often because Ouro restarted since it began, which ended it.", fix: "List yours with shell_status, or run the command in the background again." },
      { code: "invalid-arguments", means: "id is missing or isn't text.", fix: "Call shell_tail again with the id shell returned." },
    ] },
  },
]
