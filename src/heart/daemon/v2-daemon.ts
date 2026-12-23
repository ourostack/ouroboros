// The Rust v2 daemon (ouro-v2), as the v1 CLI sees it. While ouro-v2 serves a bundle it keeps
// `<bundle>/state/daemon.json` naming its process, and removes the file when it stops (DaemonDescriptor in
// engine/crates/ouro-daemon/src/control_api.rs; engine/crates/ouro-cli/tests/cli.rs pins its place and `pid`).
// Nothing in ouro-v2 reads the v1 daemon's message queue, so v1 checks here before queuing for an agent.
import { spawn } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { shellArg } from "./mcp-canary"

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
 * Whether `bundleRoot` belongs to an ouro-v2 agent, running or not: its bundle-meta.json says so, or its agent.json has
 * `providerFallback` split by lane, which only ouro-v2 reads. The second sign matters because v1 releases before this
 * check rewrote bundle-meta.json without its `engine`.
 */
export function isV2Bundle(bundleRoot: string): boolean {
  if (readJsonObject(path.join(bundleRoot, "bundle-meta.json")).engine === "rust-v2") return true
  const fallback = readJsonObject(path.join(bundleRoot, "agent.json")).providerFallback
  return typeof fallback === "object" && fallback !== null && !Array.isArray(fallback)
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

/** Opens `ouro-v2 chat` on the bundle in this terminal and resolves with its exit code; throws `v2-missing` when ouro-v2 isn't installed. */
export async function startV2Chat(agent: string, bundleRoot: string, lookup: OuroV2Lookup = {}): Promise<number> {
  const binary = findOuroV2Binary(lookup)
  if (!binary) {
    const message = [
      `${agent} runs on ouro-v2, and ouro-v2 isn't on this terminal's PATH or in ~/.local/bin, so the chat can't open.`,
      `If it is installed somewhere else, run it from there: <path to ouro-v2> chat --bundle ${shellArg(bundleRoot)}`,
      "If it isn't installed, install it, then run this again: https://github.com/ourostack/ouroboros/blob/main/engine/README.md#install-a-shared-binary",
    ].join("\n")
    throw Object.assign(new Error(message), { code: "v2-missing" })
  }
  emitNervesEvent({
    component: "daemon",
    event: "daemon.v2_chat_opened",
    message: "handed the chat to ouro-v2",
    meta: { agent, bundleRoot, binary },
  })
  // Ctrl-C reaches both processes. ouro-v2 decides what it means; this one must outlive it to pass on its exit code.
  const leaveToChild = (): void => {}
  process.on("SIGINT", leaveToChild)
  try {
    return await new Promise<number>((resolve, reject) => {
      const child = spawn(binary, ["chat", "--bundle", bundleRoot], { stdio: "inherit" })
      child.once("error", reject)
      child.once("exit", (code, signal) => resolve(code ?? 128 + os.constants.signals[signal!]))
    })
  } finally {
    process.off("SIGINT", leaveToChild)
  }
}
