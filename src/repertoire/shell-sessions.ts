import { spawn, type ChildProcess } from "child_process"
import { randomUUID } from "crypto"
import { emitNervesEvent } from "../nerves/runtime"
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

/** The end of a line too long to keep, such as a progress bar's. It starts at a space, so a saved key is dropped whole and not cut in half. */
function lineTail(text: string): string {
  if (text.length <= TOOL_MAX_CHARS) return text
  const tail = text.slice(-TOOL_MAX_CHARS)
  const space = tail.search(/\s/)
  return space < 0 ? "" : tail.slice(space + 1)
}

/** Runs in `cwd` when given, else in the owner's home. */
export function spawnBackgroundShell(command: string, owner: ShellSessionOwner, cwd?: string): ShellSession {
  const id = randomUUID()
  const proc = spawn("sh", ["-c", command], {
    cwd: cwd ?? owner.agentRoot,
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

  const appender = () => {
    // The line this stream hasn't ended yet. A line can arrive in two pieces, and a saved key split over two lines isn't recognised.
    let open: { text: string } | undefined
    return (data: Buffer) => {
      data.toString().split("\n").forEach((text, i) => {
        // A line the cap below already dropped starts again, so what comes after isn't lost with it.
        if (i === 0 && open && session.lines.includes(open)) open.text = lineTail(open.text + text)
        else if (text.length > 0 || session.lines.length > 0) session.lines.push(open = { text })
        else open = undefined
      })
      // Keep only the last MAX_OUTPUT_LINES
      if (session.lines.length > MAX_OUTPUT_LINES) session.lines = session.lines.slice(-MAX_OUTPUT_LINES)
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
