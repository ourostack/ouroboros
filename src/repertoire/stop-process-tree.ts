import { execFileSync } from "child_process"
import * as fs from "fs"
import { DAEMON_PLIST_LABEL } from "../heart/daemon/launchd"
import { emitNervesEvent } from "../nerves/runtime"

export interface ProcessRow {
  pid: number
  parent: number
  group: number
  /** It has ended and only waits to be collected. */
  ended: boolean
}

/** One row of `/proc/<pid>/stat`. The name, in brackets, may hold spaces and brackets of its own. */
export function parseProcStat(text: string): ProcessRow {
  const [state, parent, group] = text.slice(text.lastIndexOf(")") + 2).split(" ")
  return { pid: parseInt(text, 10), parent: Number(parent), group: Number(group), ended: state === "Z" || state === "X" }
}

/** One row of `ps -A -o pid=,ppid=,pgid=,stat=`. */
export function parsePsRow(line: string): ProcessRow {
  const [pid, parent, group, state] = line.trim().split(/\s+/)
  return { pid: Number(pid), parent: Number(parent), group: Number(group), ended: state.startsWith("Z") }
}

/** One row of the Windows list. Windows has no process groups, and doesn't list what has ended. */
export function parseWindowsRow(line: string): ProcessRow {
  const [pid, parent] = line.trim().split(" ")
  return { pid: Number(pid), parent: Number(parent), group: 0, ended: false }
}

/** Every process on this machine. Linux is read from /proc, because a small container has no `ps`. */
export function listProcesses(): ProcessRow[] {
  if (process.platform === "win32") {
    const list = 'Get-CimInstance Win32_Process | ForEach-Object { "$($_.ProcessId) $($_.ParentProcessId)" }'
    return execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", list], { encoding: "utf8", windowsHide: true }).trim().split("\n").map(parseWindowsRow)
  }
  if (process.platform !== "linux") {
    return execFileSync("/bin/ps", ["-A", "-o", "pid=,ppid=,pgid=,stat="], { encoding: "utf8" }).trim().split("\n").map(parsePsRow)
  }
  return fs.readdirSync("/proc").filter((name) => /^\d+$/.test(name)).flatMap((name) => {
    try {
      return [parseProcStat(fs.readFileSync(`/proc/${name}/stat`, "utf8"))]
    } catch {
      return [] // It ended while we were reading.
    }
  })
}

/** Why the system refused to signal a process, or a group when negative. One that has gone needs no signal. */
function refusal(target: number, signal: NodeJS.Signals): unknown {
  try {
    process.kill(target, signal)
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ESRCH") return error
  }
  return undefined
}

/** Whether a process, or anything in a group when negative, is still there. */
export function remains(target: number): boolean {
  try {
    return process.kill(target, 0)
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH"
  }
}

/** Whether anything is left in the process group `group`. */
export function groupRemains(group: number): boolean {
  return remains(-group)
}

/** Kills what `pid` leads, with no time to tidy up. For a process that is itself exiting. */
export function killAtOnce(pid: number): void {
  for (const target of [-pid, pid]) refusal(target, "SIGKILL")
}

const groups = new Set<number>()
function killGroups(): void {
  for (const group of groups) refusal(-group, "SIGKILL")
}

/** Whether we run in the daemon's launchd job. When that ends, even by a crash, launchd ends what is left in its group. */
export function inLaunchdJob(): boolean {
  return process.env.XPC_SERVICE_NAME === DAEMON_PLIST_LABEL
}

/**
 * Under the daemon's launchd job, kills `group` when this process exits: launchd ends what is left in the job's own
 * group, and would miss a command in a group of its own. Call what it returns once the command has ended.
 */
export function endWithUs(group: number): () => void {
  if (!inLaunchdJob()) return () => undefined
  if (groups.size === 0) process.on("exit", killGroups)
  groups.add(group)
  return () => {
    groups.delete(group)
    if (groups.size === 0) process.removeListener("exit", killGroups)
  }
}

/** Whether `row` is a running process in the group `group` or below those in `found`, and not in `found` yet. */
function isNew(row: ProcessRow, group: number | undefined, found: Set<number>): boolean {
  return !row.ended && !found.has(row.pid) && (row.group === group || found.has(row.parent) || found.has(row.group))
}

/** What `stopProcessTree(root)` would stop, by the same rule. */
export function processTree(root: number, rows: ProcessRow[]): Set<number> {
  const found = new Set([root])
  for (let fresh = rows; fresh.length > 0;) {
    fresh = rows.filter((row) => isNew(row, root, found))
    for (const { pid } of fresh) found.add(pid)
  }
  return found
}

/** Pauses `known`, the process group `group` and everything below them, looking until nothing is new. */
function pause(group: number | undefined, known: number[], list: () => ProcessRow[]): { found: Set<number>; listed: boolean } {
  const found = new Set(known)
  if (group) refusal(-group, "SIGSTOP")
  for (const pid of found) refusal(pid, "SIGSTOP")
  try {
    for (let grew = true; grew;) {
      grew = false
      for (const row of list()) {
        if (!isNew(row, group, found)) continue
        found.add(row.pid)
        grew = true
        refusal(row.pid, "SIGSTOP")
      }
    }
    return { found, listed: true }
  } catch (error) {
    emitNervesEvent({
      level: "warn", component: "repertoire", event: "repertoire.shell.tree_unread",
      message: "could not list processes, so only the command's own process group is stopped", meta: { group, error: String(error) },
    })
    return { found, listed: false }
  }
}

// 1 s: Claude 2026-12-27, room to remove a lock file while Stop still feels immediate; guess, not measured
const TIDY_UP_MS = 1_000
// 25 ms: Claude 2026-12-27, a wait nobody notices; guess, not measured
const LOOK_AGAIN_MS = 25

/**
 * Stops the process group `root` leads and everything below `root`, including what moved to a session of its own
 * (`setsid`, Node's `detached`), which a signal to the group misses. Each process is paused as it is found, so none
 * can start another while we look. All are asked to end, so they can tidy up, and what is left after a second is
 * killed. Rejects when something is left running.
 *
 * One kind gets away: a process in its own session whose parent has already ended, which nothing ties to the command.
 */
export async function stopProcessTree(root: number, list: () => ProcessRow[] = listProcesses): Promise<void> {
  const asked = [...pause(root, [root], list).found]
  for (const signal of ["SIGTERM", "SIGCONT"] as const) {
    refusal(-root, signal)
    for (const pid of asked) refusal(pid, signal)
  }
  // Once a number is seen gone it is not signalled again, because it may become another program's.
  let left = asked
  let group: number | undefined = root
  for (let waited = 0; waited < TIDY_UP_MS; waited += LOOK_AGAIN_MS) {
    await new Promise((resolve) => setTimeout(resolve, LOOK_AGAIN_MS))
    left = left.filter(remains)
    if (group && !groupRemains(group)) group = undefined
    if (left.length === 0 && !group) break
  }
  if (left.length > 0 || group) kill(group, left, list)
  emitNervesEvent({ component: "repertoire", event: "repertoire.shell.tree_stopped", message: "stopped a command and what it started", meta: { root, asked: asked.length, killed: left.length } })
}

function kill(group: number | undefined, known: number[], list: () => ProcessRow[]): void {
  const { found, listed } = pause(group, known, list)
  const groupRefused = group && refusal(-group, "SIGKILL")
  const refused = new Map<number, unknown>()
  for (const pid of found) {
    const why = refusal(pid, "SIGKILL")
    if (why) refused.set(pid, why)
  }
  if (groupRefused && !listed) throw groupRefused
  // macOS also refuses a signal to a process that has ended and waits to be collected. That one needs no stopping.
  const running = refused.size === 0 ? undefined : list().find(({ pid, ended }) => !ended && refused.has(pid))
  if (running) throw refused.get(running.pid)
}
