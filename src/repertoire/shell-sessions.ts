import { spawn, type ChildProcess } from "child_process"
import { randomUUID } from "crypto"
import { emitNervesEvent } from "../nerves/runtime"
import { valueHider } from "./hidden-values"
import { commandStarted, commandsHaveEnded } from "./running-commands"
import { stopProcessTree } from "./stop-process-tree"
import { TOOL_MAX_CHARS } from "./tool-limits"

export interface ShellSession {
  id: string
  command: string
  status: "running" | "exited"
  exitCode: number | null
  pid: number | undefined
  startedAt: number
  output: string[]
}

export type ShellSessionOwner = Readonly<{ agentName: string; agentRoot: string }>

interface LiveSession {
  owner: ShellSessionOwner
  process: ChildProcess
  info: Omit<ShellSession, "output">
  lines: { text: string }[]
}

const sessions = new Map<string, LiveSession>()
const MAX_OUTPUT_LINES = 200

/** The end of a line too long to keep, such as a progress bar's. Saved keys are hidden first, since the cut could leave half of one. */
function lineTail(text: string, owner: ShellSessionOwner): string {
  // Cut only at twice what is kept, so a line that keeps growing isn't searched again for each new piece.
  return text.length <= 2 * TOOL_MAX_CHARS ? text : valueHider(owner).hide(text).slice(-TOOL_MAX_CHARS)
}

/** Runs in `cwd` when given, else in the owner's home. */
export function spawnBackgroundShell(command: string, owner: ShellSessionOwner, env?: NodeJS.ProcessEnv, cwd?: string): ShellSession {
  if (commandsHaveEnded()) throw new Error("the command did not start because Ouro is stopping")
  const id = randomUUID()
  const proc = spawn("sh", ["-c", command], {
    cwd: cwd ?? owner.agentRoot,
    env,
    stdio: ["pipe", "pipe", "pipe"],
  })

  const session: LiveSession = {
    owner: Object.freeze({ ...owner }),
    process: proc,
    info: {
      id,
      command,
      status: "running",
      exitCode: null,
      pid: proc.pid,
      startedAt: Date.now(),
    },
    lines: [],
  }

  if (proc.pid) {
    const pid = proc.pid
    let stopping = false
    const over = commandStarted(pid, () => {
      stopping = true
      stopProcessTree(pid).catch((error: unknown) => {
        emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.shell.background_left", message: "could not end a background command as this process stops", meta: { id, pid, error: String(error) } })
      }).finally(over)
    })
    // Once the shell has ended its number may become another program's, so nothing can be stopped by it.
    // While it is being stopped, what it started may take longer to end than the shell does.
    proc.once("exit", () => { if (!stopping) over() })
  }

  // Each stream's line that hasn't ended yet. A line can arrive in two pieces, and a saved key split over two lines isn't recognised.
  const unfinished = new Set<{ text: string }>()
  const appender = () => {
    let open: { text: string } | undefined
    return (data: Buffer) => {
      data.toString().split("\n").forEach((text, i) => {
        if (i > 0 || !open) {
          if (open) unfinished.delete(open)
          open = undefined
          if (text.length === 0 && session.lines.length === 0) return
          open = { text: "" }
          unfinished.add(open)
        } else {
          // Moved to the end, where the newest output is looked for.
          session.lines.splice(session.lines.indexOf(open), 1)
        }
        open.text = lineTail(open.text + text, session.owner)
        session.lines.push(open)
      })
      // Keep only the last MAX_OUTPUT_LINES, and any line that hasn't ended.
      let extra = session.lines.length - MAX_OUTPUT_LINES
      if (extra > 0) session.lines = session.lines.filter((line) => unfinished.has(line) || extra-- <= 0)
    }
  }

  proc.stdout?.on("data", appender())
  proc.stderr?.on("data", appender())

  proc.on("close", (code) => {
    session.info.status = "exited"
    session.info.exitCode = code
    emitNervesEvent({
      component: "repertoire",
      event: "repertoire.shell.process_exit",
      message: "background shell process exited",
      meta: { id, command, exitCode: code, pid: proc.pid },
    })
  })

  sessions.set(id, session)

  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.shell.spawn",
    message: "spawned background shell session",
    meta: { id, command, pid: proc.pid },
  })

  return { ...session.info, output: [] }
}

export function getShellSession(id: string, owner: ShellSessionOwner): ShellSession | undefined {
  const session = sessions.get(id)
  if (!session || session.owner.agentName !== owner.agentName || session.owner.agentRoot !== owner.agentRoot) return undefined
  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.shell.status_check",
    message: "checked shell session status",
    meta: { id, status: session.info.status, exitCode: session.info.exitCode },
  })
  return { ...session.info, output: session.lines.map((line) => line.text) }
}

export function listShellSessions(owner: ShellSessionOwner): ShellSession[] {
  return Array.from(sessions.values()).filter((session) =>
    session.owner.agentName === owner.agentName && session.owner.agentRoot === owner.agentRoot).map((s) => ({
    id: s.info.id,
    command: s.info.command,
    status: s.info.status,
    exitCode: s.info.exitCode,
    pid: s.info.pid,
    startedAt: s.info.startedAt,
    output: [], // Don't include full output in listing
  }))
}

export function tailShellSession(id: string, owner: ShellSessionOwner, lines = 50): string | undefined {
  const session = sessions.get(id)
  if (!session || session.owner.agentName !== owner.agentName || session.owner.agentRoot !== owner.agentRoot) return undefined
  const tail = session.lines.slice(-lines).map((line) => line.text)
  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.shell.tail",
    message: "tailed shell session output",
    meta: { id, requestedLines: lines, returnedLines: tail.length },
  })
  return tail.join("\n")
}

/** Reset all sessions (for testing) */
export function resetShellSessions(): void {
  for (const session of sessions.values()) {
    if (session.info.status === "running") {
      session.process.kill()
    }
  }
  sessions.clear()
}

// ── Destructive Pattern Detection ──

interface DestructivePattern {
  name: string
  regex: RegExp
}

const DESTRUCTIVE_PATTERNS: DestructivePattern[] = [
  { name: "rm -rf root/home", regex: /rm\s+-rf\s+[/~]/ },
  { name: "git push --force", regex: /git\s+push\s+--force/ },
  { name: "git reset --hard", regex: /git\s+reset\s+--hard/ },
  { name: "git clean -f", regex: /git\s+clean\s+-f/ },
  { name: "git branch -D", regex: /git\s+branch\s+-D/ },
  { name: "fork bomb", regex: /:\(\)\s*\{/ },
  { name: "write to raw device", regex: />\s*\/dev\/sd/ },
  { name: "git checkout .", regex: /git\s+checkout\s+\./ },
  { name: "git stash drop", regex: /git\s+stash\s+drop/ },
]

/**
 * Detect destructive patterns in a shell command.
 * Returns list of matched pattern names. Empty array = safe.
 * This is a friction layer, not a hard block.
 */
export function detectDestructivePatterns(command: string): string[] {
  const matched: string[] = []
  for (const pattern of DESTRUCTIVE_PATTERNS) {
    if (pattern.regex.test(command)) {
      matched.push(pattern.name)
    }
  }
  return matched
}
