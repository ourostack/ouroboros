import { execFileSync } from "child_process"
import * as fs from "fs"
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

/** Every process on this machine. Linux is read from /proc, because a small container has no `ps`. */
export function listProcesses(): ProcessRow[] {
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

/** Whether anything is left in the process group `group`. */
export function groupRemains(group: number): boolean {
  try {
    return process.kill(-group, 0)
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH"
  }
}

const groups = new Set<number>()
function killGroups(): void {
  for (const group of groups) refusal(-group, "SIGKILL")
}

/**
 * Kills `group` when this process exits. A group of its own is missed by whatever ends ours, such as launchd stopping
 * the daemon. Call what it returns once the command has ended.
 */
export function endWithUs(group: number): () => void {
  if (groups.size === 0) process.on("exit", killGroups)
  groups.add(group)
  return () => {
    groups.delete(group)
    if (groups.size === 0) process.removeListener("exit", killGroups)
  }
}

/**
 * Kills the process group `root` leads and everything below `root`, including what moved to a session of its own
 * (`setsid`, Node's `detached`), which a signal to the group misses. Each process is paused as it is found, so none
 * can start another while we look. Throws when something is left running.
 *
 * One kind gets away: a process in its own session whose parent has already ended, which nothing ties to the command.
 */
export function stopProcessTree(root: number, list: () => ProcessRow[] = listProcesses): void {
  const found = new Set<number>()
  let listed = true
  refusal(-root, "SIGSTOP")
  try {
    for (let grew = true; grew;) {
      grew = false
      for (const { pid, parent, group, ended } of list()) {
        if (ended || found.has(pid) || !(pid === root || group === root || found.has(parent) || found.has(group))) continue
        found.add(pid)
        grew = true
        refusal(pid, "SIGSTOP")
      }
    }
  } catch (error) {
    listed = false
    emitNervesEvent({
      level: "warn", component: "repertoire", event: "repertoire.shell.tree_unread",
      message: "could not list processes, so only the command's own process group is stopped", meta: { root, error: String(error) },
    })
  }
  const groupRefused = refusal(-root, "SIGKILL")
  if (groupRefused && !listed) throw groupRefused
  const refused = new Map<number, unknown>()
  for (const pid of found) {
    const why = refusal(pid, "SIGKILL")
    if (why) refused.set(pid, why)
  }
  // macOS also refuses a signal to a process that has ended and waits to be collected. That one needs no stopping.
  const left = refused.size === 0 ? undefined : list().find(({ pid, ended }) => !ended && refused.has(pid))
  if (left) throw refused.get(left.pid)
  emitNervesEvent({ component: "repertoire", event: "repertoire.shell.tree_stopped", message: "stopped a command and what it started", meta: { root, processes: found.size } })
}
