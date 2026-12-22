// The Rust v2 daemon (ouro-v2), as the v1 CLI sees it. While ouro-v2 serves a bundle it keeps
// `<bundle>/state/daemon.json` naming its process, and removes the file when it stops (DaemonDescriptor in
// engine/crates/ouro-daemon/src/control_api.rs; engine/crates/ouro-cli/tests/ouro-cli/cli.rs pins its place and `pid`).
// Nothing in ouro-v2 reads the v1 daemon's message queue, so v1 checks here before queuing for an agent.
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
