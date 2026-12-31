import { execFileSync } from "child_process"
import * as fs from "fs"
import * as path from "path"
import { probeHabitProcessStartedAt } from "../heart/habits/habit-lifecycle"
import { getOuroCliHome } from "../heart/versioning/ouro-version-manager"
import { emitNervesEvent } from "../nerves/runtime"
import { killAtOnce, listProcesses, processTree, remains, type ProcessRow } from "./stop-process-tree"

/**
 * The shell commands this process runs. They end when it is told to stop, so none is left with nobody watching it.
 *
 * One command is left alone: the one that runs the `ouro` replacing or stopping us. Ending it would end that `ouro` too,
 * and leave no Ouro running. Such an `ouro` leaves a file under its own number first, and takes it away as it exits.
 */
interface RunningCommand {
  stop: () => void
  over: Promise<void>
  /** Another reason to leave it alone. */
  isKept?: () => boolean
}

const running = new Map<number, RunningCommand>()
const kept = new Set<number>()
let ending: Promise<void> | undefined
let onTermToo = false

/** Whether this process is ending, so nothing more may start. */
export function commandsHaveEnded(): boolean {
  return ending !== undefined
}

/** Whether the command `pid` leads outlives this process, so the end of its turn must not stop it either. */
export function commandIsKept(pid: number): boolean {
  return kept.has(pid)
}

/** Notes a running command. Call what it returns once the command is over. */
export function commandStarted(pid: number, stop: () => void, isKept?: () => boolean): () => void {
  let done!: () => void
  const over = new Promise<void>((resolve) => { done = resolve })
  if (onTermToo && running.size === 0) for (const signal of ENDINGS) process.on(signal, onTerm)
  running.set(pid, { stop, over, isKept })
  return () => {
    running.delete(pid)
    if (running.size === 0) stopListening()
    done()
  }
}

/** Before this process exits: ends its commands with everything they started, and lets none start. */
export function endCommands(): Promise<void> {
  ending ??= endAll()
  return ending
}

async function endAll(): Promise<void> {
  if (running.size === 0) return
  const ouros = replacingOuros()
  let rows: ProcessRow[] | undefined
  try {
    if (ouros.length > 0) rows = listProcesses()
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.commands.kept_unread", message: "could not tell which command runs the ouro that is stopping us, so every command is left running", meta: { error: String(error) } })
  }
  const runsAnOuro = (pid: number): boolean => {
    if (ouros.length === 0) return false
    if (!rows) return true
    const tree = processTree(pid, rows)
    return ouros.some((ouro) => tree.has(ouro))
  }
  const toEnd = [...running].filter(([pid, { isKept }]) => {
    if (!isKept?.() && !runsAnOuro(pid)) return true
    kept.add(pid)
    return false
  })
  emitNervesEvent({ component: "repertoire", event: "repertoire.commands.ending", message: "ending the commands that are running, because this process is stopping", meta: { ending: toEnd.length, kept: kept.size } })
  // A command that is slow to end may outlast the time this process has.
  const killLeft = (): void => { for (const [pid] of toEnd) if (running.has(pid)) killAtOnce(pid) }
  process.on("exit", killLeft)
  for (const [, { stop }] of toEnd) stop()
  await Promise.all(toEnd.map(([, { over }]) => over))
  process.removeListener("exit", killLeft)
}

// SIGHUP is what closing a terminal's window sends.
const ENDINGS = ["SIGTERM", "SIGHUP"] as const

function stopListening(): void {
  for (const signal of ENDINGS) process.removeListener(signal, onTerm)
}

function onTerm(signal: NodeJS.Signals): void {
  if (ending) return
  void endCommands().then(() => {
    stopListening()
    process.kill(process.pid, signal)
  })
}

/**
 * For a process that has no other answer to SIGTERM or SIGHUP: its commands end before it does. Nothing listens while no
 * command runs, so a stuck process still ends at once.
 */
export function endCommandsOnTerm(): void {
  onTermToo = true
}

/** When `pid` started, so its number isn't mistaken for a later program's. Null when it has gone. */
export function startOf(pid: number): string | null {
  if (process.platform === "linux") return probeHabitProcessStartedAt(pid)
  try {
    // `ps` words the time for its caller's language and time zone. Fixed ones let every process read the same words.
    return execFileSync("/bin/ps", ["-o", "lstart=", "-p", String(pid)], {
      encoding: "utf8", stdio: ["ignore", "pipe", "ignore"], env: { ...process.env, LC_ALL: "C", TZ: "UTC" },
    }).trim() || null
  } catch {
    return null
  }
}

const folder = (): string => path.join(getOuroCliHome(), "daemon", "replacing-ouros")

let marked = false
/** Called by an `ouro` that is about to stop the daemon or start another, so a command it runs in is left alone. */
export function markReplacingOuro(): void {
  if (marked) return
  const file = path.join(folder(), String(process.pid))
  try {
    fs.mkdirSync(folder(), { recursive: true })
    // The other side never sees half a file under the real name.
    fs.writeFileSync(`${file}.new`, startOf(process.pid) ?? "")
    fs.renameSync(`${file}.new`, file)
    marked = true
    process.once("exit", () => fs.rmSync(file, { force: true }))
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.commands.mark_failed", message: "could not say that this ouro is replacing the daemon, so a command that runs it may be stopped", meta: { error: String(error) } })
  }
}

/** Every `ouro` now stopping or replacing the daemon. Files left by ones that were killed are cleared away. */
function replacingOuros(): number[] {
  if (!fs.statSync(folder(), { throwIfNoEntry: false })?.isDirectory()) return []
  return fs.readdirSync(folder()).filter((name) => /^\d+$/.test(name)).map(Number).filter((pid) => {
    const file = path.join(folder(), String(pid))
    if (remains(pid)) {
      const now = startOf(pid)
      let then = ""
      try { then = fs.readFileSync(file, "utf8") } catch { /* it exited just now, and took its file away */ }
      // Unsure is not gone: stopping a live `ouro up` costs more than leaving one command.
      if (!now || !then || then === now) return true
    }
    fs.rmSync(file, { force: true })
    return false
  })
}
