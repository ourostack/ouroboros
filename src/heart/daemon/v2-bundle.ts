// Whether a bundle belongs to an ouro-v2 agent. It imports next to nothing, because the post-tool-use hook asks it on
// every tool call. While ouro-v2 serves a bundle it keeps `<bundle>/state/daemon.json` naming its process, and removes
// the file when it stops (DaemonDescriptor in engine/crates/ouro-daemon/src/control_api.rs;
// engine/crates/ouro-cli/tests/cli.rs pins its place and `pid`). Nothing in ouro-v2 reads the v1 daemon's message queue,
// so v1 checks here before queuing for an agent.
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"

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

/** The JSON object in `file`, or an empty one when it is missing or doesn't parse. */
export function readJsonObject(file: string): Record<string, unknown> {
  try {
    return (JSON.parse(fs.readFileSync(file, "utf-8")) ?? {}) as Record<string, unknown>
  } catch {
    return {}
  }
}
