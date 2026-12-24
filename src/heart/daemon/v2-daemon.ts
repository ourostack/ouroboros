// The Rust v2 daemon (ouro-v2), as the v1 CLI sees it. While ouro-v2 serves a bundle it keeps
// `<bundle>/state/daemon.json` naming its process, and removes the file when it stops (DaemonDescriptor in
// engine/crates/ouro-daemon/src/control_api.rs; engine/crates/ouro-cli/tests/cli.rs pins its place and `pid`).
// Nothing in ouro-v2 reads the v1 daemon's message queue, so v1 checks here before queuing for an agent.
import { spawn } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { isLibraryKind, listAllBundleAgents, type AgentDiscoveryOptions } from "./agent-discovery"

/** The ouro-v2 daemon serving a bundle now. */
export interface LiveV2Daemon {
  /** The daemon's process, which is running. */
  pid: number
}

/** The ouro-v2 daemon serving `bundleRoot`, or null when there is none: no descriptor, an unreadable one, or its process has exited. */
export function findLiveV2Daemon(bundleRoot: string): LiveV2Daemon | null {
  let pid: unknown
  try {
    pid = (JSON.parse(fs.readFileSync(path.join(bundleRoot, "state", "daemon.json"), "utf-8")) as { pid?: unknown }).pid
  } catch {
    return null
  }
  if (typeof pid !== "number" || !Number.isSafeInteger(pid) || pid <= 0 || !isProcessRunning(pid)) return null
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_daemon_found",
    message: "an ouro-v2 daemon serves this bundle",
    meta: { bundleRoot, pid },
  })
  return { pid }
}

function isProcessRunning(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    // EPERM: the process exists and belongs to another user.
    return (error as NodeJS.ErrnoException).code === "EPERM"
  }
}

/**
 * Whether `bundleRoot` belongs to an ouro-v2 agent, running or not: its bundle-meta.json says so, it holds ouro-v2's
 * database (removed on a rollback to v1), or its agent.json has `providerFallback` split by lane, which only ouro-v2
 * reads. The other signs matter because older v1 releases rewrote bundle-meta.json without its `engine`; the database
 * stays on its machine, and the fallback travels with the bundle.
 */
export function isV2Bundle(bundleRoot: string): boolean {
  if (readJsonObject(path.join(bundleRoot, "bundle-meta.json")).engine === "rust-v2") return true
  if (fs.existsSync(path.join(bundleRoot, "state", "ouro.db"))) return true
  const fallback = readJsonObject(path.join(bundleRoot, "agent.json")).providerFallback
  return typeof fallback === "object" && fallback !== null && !Array.isArray(fallback)
}

/** Whether ouro-v2 runs this bundle's agent, or is meant to. */
export function runsOnOuroV2(bundleRoot: string): boolean {
  return isV2Bundle(bundleRoot) || findLiveV2Daemon(bundleRoot) !== null
}

/**
 * The agents under `bundlesRoot` when all of them run on ouro-v2, so this machine has no use for the v1 daemon; empty
 * when any runs on v1, or there are none. It reads the folders itself: the v1 lists leave out an ouro-v2 agent that is
 * disabled, has no vault, sync or v1 sense, or has an agent.json that doesn't parse, and none of those makes it v1's.
 */
export function agentsOnV2OnlyMachine(bundlesRoot: string): string[] {
  const rows = new Map(listAllBundleAgents({ bundlesRoot }).map((row) => [row.name, row]))
  const v2Agents: string[] = []
  for (const agent of bundleNames(bundlesRoot)) {
    const bundleRoot = path.join(bundlesRoot, `${agent}.ouro`)
    const row = rows.get(agent)
    if (row && isLibraryKind(row.kind)) continue
    if (runsOnOuroV2(bundleRoot)) v2Agents.push(agent)
    // No row with an agent.json there means it doesn't parse: it may be a v1 agent.
    else if (row ? row.enabled && row.managementBlockedReason === undefined : fs.existsSync(path.join(bundleRoot, "agent.json"))) return []
  }
  return v2Agents
}

/**
 * The agents a person can pick for a command: the ones v1 can run, and every enabled ouro-v2 agent, which needs no vault,
 * sync or v1 sense. The v1 daemon starts from listHomeBundleAgents, which leaves those ouro-v2 agents out.
 */
export function listChoosableAgents(options: AgentDiscoveryOptions & { bundlesRoot: string }): string[] {
  return listAllBundleAgents(options)
    .filter((row) => row.enabled && !isLibraryKind(row.kind))
    .filter((row) => row.managementBlockedReason === undefined || runsOnOuroV2(path.join(options.bundlesRoot, `${row.name}.ouro`)))
    .map((row) => row.name)
}

/** An ouro-v2 agent whose bundle is on this machine. */
export interface V2Agent {
  name: string
  bundleRoot: string
  enabled: boolean
  /** Whether it has run on this machine, or launchd is meant to run it here. A bundle that was only cloned may belong to an agent running on another machine. */
  here: boolean
}

/** Every ouro-v2 agent under `bundlesRoot`, with one whose agent.json doesn't parse counted as enabled. */
export function listV2Agents(bundlesRoot: string, homeDir: string = os.homedir()): V2Agent[] {
  const rows = new Map(listAllBundleAgents({ bundlesRoot }).map((row) => [row.name, row]))
  return bundleNames(bundlesRoot)
    .map((name) => {
      const bundleRoot = path.join(bundlesRoot, `${name}.ouro`)
      // listAllBundleAgents leaves out a bundle that is a link to one kept elsewhere.
      return { name, bundleRoot, row: rows.get(name) ?? readJsonObject(path.join(bundleRoot, "agent.json")) }
    })
    .filter(({ row, bundleRoot }) => !isLibraryKind(row.kind) && runsOnOuroV2(bundleRoot))
    .map(({ name, row, bundleRoot }) => ({
      name,
      bundleRoot,
      enabled: row.enabled !== false,
      here: [
        path.join(bundleRoot, "state", "ouro.db"),
        path.join(bundleRoot, "state", "daemon.json"),
        path.join(homeDir, "Library", "LaunchAgents", `bot.ouro.v2.${name}.plist`),
      ].some((file) => fs.existsSync(file)),
    }))
}

function bundleNames(bundlesRoot: string): string[] {
  try {
    return fs.readdirSync(bundlesRoot).filter((name) => name.endsWith(".ouro")).map((name) => name.slice(0, -".ouro".length)).sort()
  } catch {
    return []
  }
}

function readJsonObject(file: string): Record<string, unknown> {
  try {
    return (JSON.parse(fs.readFileSync(file, "utf-8")) ?? {}) as Record<string, unknown>
  } catch {
    return {}
  }
}

/** Where to look for the ouro-v2 program: the machine it is on, so tests can name another. */
export interface OuroV2Lookup {
  searchPath?: string
  homeDir?: string
  platform?: NodeJS.Platform
}

/** The installed ouro-v2 program, from PATH or else ~/.local/bin, its documented place; null when there is none. */
export function findOuroV2Binary(lookup: OuroV2Lookup = {}): string | null {
  const { searchPath = process.env.PATH ?? "", homeDir = os.homedir(), platform = process.platform } = lookup
  const name = platform === "win32" ? "ouro-v2.exe" : "ouro-v2"
  const dirs = [...searchPath.split(path.delimiter).filter(Boolean), path.join(homeDir, ".local", "bin")]
  return dirs.map((dir) => path.join(dir, name)).find(isExecutableFile) ?? null
}

function isExecutableFile(file: string): boolean {
  try {
    fs.accessSync(file, fs.constants.X_OK)
    return fs.statSync(file).isFile()
  } catch {
    return false
  }
}

/** Opens `ouro-v2 chat` on the bundle in this terminal and resolves with its exit code, or null when ouro-v2 isn't installed. */
export async function startV2Chat(agent: string, bundleRoot: string, lookup: OuroV2Lookup = {}): Promise<number | null> {
  const binary = findOuroV2Binary(lookup)
  if (!binary) return null
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_chat_opened",
    message: "handed the chat to ouro-v2",
    meta: { agent, bundleRoot, binary },
  })
  return await runInTerminal(binary, ["chat", "--bundle", bundleRoot])
}

/** Runs one `ouro-v2` command line in this terminal and resolves with its exit code, or null when ouro-v2 isn't installed. */
export async function runV2Command(name: string, args: string[], lookup: OuroV2Lookup = {}): Promise<number | null> {
  const binary = findOuroV2Binary(lookup)
  if (!binary) return null
  // The arguments stay out of the log: a memory search's words can be private.
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_command_run",
    message: "handed a command to ouro-v2",
    meta: { command: name, binary },
  })
  return await runInTerminal(binary, args)
}

/** How a captured `ouro-v2` command ended. */
export interface V2Answer {
  /** Null when it took too long: it was stopped, so what it did is unknown, or left running when that was asked for. */
  exitCode: number | null
  stdout: string
  stderr: string
  /** The folder where one left running goes on writing its output. The system clears old temporary folders. */
  outputDir?: string
}

// Origin: the agent session building #3238 chose 2 minutes on 2026-12-24, so that one stuck agent can't hide the others
// from `ouro status`, `up`, `stop` and `doctor`. A guess with room to spare: ouro-v2's own longest wait for a start is
// 25 seconds (UP_ANSWERS in engine/crates/ouro-cli/src/lib.rs). Raise it if a healthy command ever needs longer.
const V2_ANSWERS_WITHIN_MS = 2 * 60_000

/** How long to wait for an `ouro-v2` command, and what happens to one that takes longer. */
export interface V2Patience {
  withinMs?: number
  /** Let it finish by itself after the wait, even once this process and its launchd job have ended. */
  leaveRunning?: boolean
}

/** Runs one `ouro-v2` command line and resolves with what it printed, or null when ouro-v2 isn't installed. */
export async function captureV2Command(args: string[], lookup: OuroV2Lookup & V2Patience = {}): Promise<V2Answer | null> {
  const binary = findOuroV2Binary(lookup)
  if (!binary) return null
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_command_captured",
    message: "asked ouro-v2 and kept its answer",
    meta: { command: args[0], binary },
  })
  // Files, because a daemon that `ouro-v2 up` leaves running could hold a pipe open and keep this waiting.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-answer-"))
  const out = path.join(dir, "out")
  const err = path.join(dir, "err")
  const outFd = fs.openSync(out, "w", 0o600)
  const errFd = fs.openSync(err, "w", 0o600)
  let leftRunning = false
  try {
    const exitCode = await new Promise<number | null>((resolve, reject) => {
      const child = spawn(binary, args, { stdio: ["ignore", outFd, errFd], detached: lookup.leaveRunning === true })
      const timer = setTimeout(() => {
        leftRunning = lookup.leaveRunning === true
        if (leftRunning) child.unref()
        else child.kill("SIGKILL")
        resolve(null)
      }, lookup.withinMs ?? V2_ANSWERS_WITHIN_MS)
      child.once("error", (error) => {
        clearTimeout(timer)
        reject(error)
      })
      child.once("exit", (code, signal) => {
        clearTimeout(timer)
        resolve(code ?? 128 + os.constants.signals[signal!])
      })
    })
    return { exitCode, stdout: fs.readFileSync(out, "utf-8"), stderr: fs.readFileSync(err, "utf-8"), ...(leftRunning ? { outputDir: dir } : {}) }
  } catch (error) {
    return { exitCode: 126, stdout: "", stderr: `${binary} can't start: ${String(error)}` }
  } finally {
    fs.closeSync(outFd)
    fs.closeSync(errFd)
    if (!leftRunning) {
      fs.rmSync(out)
      fs.rmSync(err)
      fs.rmdirSync(dir)
    }
  }
}

async function runInTerminal(binary: string, args: string[]): Promise<number> {
  // Ctrl-C reaches both processes. ouro-v2 decides what it means; this one must outlive it to pass on its exit code.
  const leaveToChild = (): void => {}
  process.on("SIGINT", leaveToChild)
  try {
    return await new Promise<number>((resolve, reject) => {
      const child = spawn(binary, args, { stdio: "inherit" })
      child.once("error", reject)
      child.once("exit", (code, signal) => resolve(code ?? 128 + os.constants.signals[signal!]))
    })
  } finally {
    process.off("SIGINT", leaveToChild)
  }
}
