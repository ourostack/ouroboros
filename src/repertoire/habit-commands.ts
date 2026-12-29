import { execFileSync } from "child_process"
import * as fs from "fs"
import * as path from "path"
import { probeHabitBootIdentity, probeHabitProcessStartedAt } from "../heart/habits/habit-lifecycle"
import { getOuroCliHome } from "../heart/versioning/ouro-version-manager"
import { emitNervesEvent } from "../nerves/runtime"
import { groupRemains, listProcesses, processTree, stopProcessTree } from "./stop-process-tree"

/**
 * The shell commands habits are running, so none outlives its run. A planned stop ends them. A crash can't, so each has
 * a file until it ends, and the habit's next run stops what an earlier one left before it starts anything.
 */
interface HabitCommand {
  agent: string
  habit: string
  /** The shell that leads the command's process group. */
  pid: number
  startedAt: string
  /** The boot it ran in, because a later one uses the same numbers again. */
  boot: string
  /** An `ouro` in the command that is replacing or stopping the daemon. Stopping it would leave no daemon. */
  keptBy?: { pid: number; startedAt: string }
}

const folder = (): string => path.join(getOuroCliHome(), "daemon", "habit-commands")
const fileOf = (pid: number): string => path.join(folder(), `${pid}.json`)

/** When `pid` started, so its number isn't mistaken for a later program's. Null when it has gone. */
function startOf(pid: number): string | null {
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

function currentBoot(): string {
  if (process.platform === "linux") return probeHabitBootIdentity()
  return execFileSync("/usr/sbin/sysctl", ["-n", "kern.bootsessionuuid"], { encoding: "utf8" }).trim()
}

/** Whether the command, or anything in its group, still runs. The system reuses no number that names a living group. */
function isRunning({ pid, startedAt, boot }: HabitCommand): boolean {
  if (boot !== currentBoot()) return false
  const now = startOf(pid)
  return now ? now === startedAt : groupRemains(pid)
}

/** Whether an `ouro` in the command is still replacing or stopping the daemon. */
function isKept({ keptBy }: HabitCommand): boolean {
  return !!keptBy?.startedAt && startOf(keptBy.pid) === keptBy.startedAt
}

function save(command: HabitCommand): void {
  fs.mkdirSync(folder(), { recursive: true })
  // A crash can't leave half a file under the real name.
  fs.writeFileSync(`${fileOf(command.pid)}.new`, JSON.stringify(command))
  fs.renameSync(`${fileOf(command.pid)}.new`, fileOf(command.pid))
}

function read(pid: number): HabitCommand | null {
  try {
    return JSON.parse(fs.readFileSync(fileOf(pid), "utf8")) as HabitCommand
  } catch {
    return null
  }
}

function forget(pid: number): void {
  try {
    fs.unlinkSync(fileOf(pid))
  } catch {
    // It was never saved. One that stays names a process that has gone, so it stops nothing.
  }
}

function saved(): HabitCommand[] {
  if (!fs.existsSync(folder())) return []
  return fs.readdirSync(folder()).filter((name) => /^\d+\.json$/.test(name)).flatMap((name) => read(parseInt(name, 10)) ?? [])
}

const running = new Map<number, { agent: string; stop: () => void; over: Promise<void> }>()
let ownProcess = false
let ending = false

/** Whether this process is ending, so a habit may start nothing more. */
export function habitCommandsHaveEnded(): boolean {
  return ending
}

/** Notes a habit's command. Call what it returns when the command is over, with whether it really ended. */
export function habitCommandStarted(agent: string, habit: string, pid: number, stop: () => void): (ended: boolean) => void {
  try {
    const startedAt = startOf(pid)
    if (startedAt) save({ agent, habit, pid, startedAt, boot: currentBoot() })
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.habit_command.unsaved", message: "could not note a habit's command, so a crash would leave it running", meta: { agent, habit, pid, error: String(error) } })
  }
  let done!: () => void
  const over = new Promise<void>((resolve) => { done = resolve })
  if (ownProcess && running.size === 0) process.on("SIGTERM", onTerm)
  running.set(pid, { agent, stop, over })
  return (ended) => {
    running.delete(pid)
    if (running.size === 0) process.removeListener("SIGTERM", onTerm)
    if (ended) forget(pid)
    done()
  }
}

/** Stops the commands `agent`'s habits are running here, except one that is replacing the daemon. */
export async function stopHabitCommands(agent: string): Promise<void> {
  await Promise.all([...running].filter(([, command]) => command.agent === agent).map(([pid, command]) => {
    const noted = read(pid)
    if (noted && isKept(noted)) return undefined
    command.stop()
    return command.over
  }))
}

/** Before a worker's own process exits: stops every habit's command, and lets none start. */
export async function endHabitCommands(): Promise<void> {
  ending = true
  await Promise.all([...new Set([...running.values()].map(({ agent }) => agent))].map(stopHabitCommands))
}

function onTerm(): void {
  if (ending) return
  void endHabitCommands().then(() => {
    process.removeListener("SIGTERM", onTerm)
    process.kill(process.pid, "SIGTERM")
  })
}

/**
 * For a worker in a process of its own: SIGTERM ends its habits' commands before it ends the worker. Nothing listens
 * while no command runs, so a stuck worker still ends at once.
 */
export function endHabitCommandsOnTerm(): void {
  ownProcess = true
}

/** The noted commands that this process runs in, so that stopping one would stop us too. */
function commandsAroundUs(): HabitCommand[] {
  const commands = saved()
  if (commands.length === 0) return []
  const rows = listProcesses()
  return commands.filter((command) => processTree(command.pid, rows).has(process.pid) && isRunning(command))
}

/** Called by an `ouro` that is about to stop the daemon. If a habit's command runs it, that command is left alone. */
export function keepHabitCommandAroundUs(): void {
  try {
    for (const command of commandsAroundUs()) save({ ...command, keptBy: { pid: process.pid, startedAt: startOf(process.pid)! } })
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.habit_command.keep_failed", message: "could not tell whether a habit's command runs this ouro, so stopping the daemon may stop it too", meta: { error: String(error) } })
  }
}

// 1 s: Claude 2026-12-28, an `ouro up` takes many seconds, so this adds little; guess, not measured
const LOOK_AGAIN_MS = 1_000
// 5 min: Claude 2026-12-28, longer than an `ouro up` should need, so one that hangs can't hold the agent's habits for good; guess, not measured
const KEPT_MS = 5 * 60_000

/** Stops what an earlier run of `habit` left running. Rejects when something can't be stopped, so no second copy starts. */
export async function stopLeftHabitCommands(agent: string, habit: string, stopped?: AbortSignal): Promise<void> {
  for (const command of saved().filter((each) => each.agent === agent && each.habit === habit)) {
    const { pid } = command
    // An `ouro up` in the command may have started this daemon, and stopping the command would then stop us as well.
    const isAroundUs = (): boolean => commandsAroundUs().some((each) => each.pid === pid)
    const until = Date.now() + KEPT_MS
    while ((isKept(command) || isAroundUs()) && Date.now() < until) {
      await new Promise((resolve) => setTimeout(resolve, LOOK_AGAIN_MS))
      stopped?.throwIfAborted()
    }
    if (isAroundUs()) throw new Error(`the command an earlier run of ${habit} left (pid ${pid}) started this daemon and has not ended, so it can't be stopped from here`)
    if (isRunning(command)) {
      await stopProcessTree(pid)
      emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.habit_command.left_stopped", message: "stopped a command an earlier run of this habit left running", meta: { agent, habit, pid } })
    }
    forget(pid)
  }
}
