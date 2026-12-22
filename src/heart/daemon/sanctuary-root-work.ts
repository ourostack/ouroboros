import * as fs from "node:fs"
import { emitNervesEvent } from "../../nerves/runtime"

/** A root process that is starting, upgrading, rolling back or installing the authority on this host. */
export interface SanctuaryRootWork { pid: number; what: string; started: number }
export interface SanctuaryRootWorkOptions { proc?: string; pid?: number; uid?: number }

/** What an argv says it is doing to the authority, or null. A wrapper (`setsid`, `env`, `timeout`) counts as what it runs. */
function rootWork(argv: string[]): string | null {
  // start.sh waits for the array and Docker, then becomes the lifecycle's boot with the same pid and start time, so it is that boot from the start.
  const at = argv.findIndex((arg) => /sanctuary-authority-root-lifecycle\.js$|\/ouro-authority\/start\.sh$|docker-man-template-transaction\.mjs$/u.test(arg))
  if (at < 0) return null
  const verb = argv[at + 1]!
  if (/^authority-/u.test(verb)) return "an authority installation"
  return ({ "--boot": "an authority boot", boot: "an authority boot", upgrade: "an upgrade", "upgrade-rollback": "a rollback", "repin-execution": "an execution repin" } as Record<string, string>)[verb] ?? null
}

/**
 * The oldest other work on the authority that started before this process, or null. Of two that start together the
 * older goes on and the younger gives way before it changes anything. Read from /proc, so a dead process holds nobody
 * up. Only this user's processes on the host itself count: a container has its own pid namespace, so nothing in one can
 * pose as host work, not even as root (the Butler's image has sudo).
 */
export function olderSanctuaryRootWork(options: SanctuaryRootWorkOptions = {}): SanctuaryRootWork | null {
  const { proc = "/proc", pid = process.pid, uid = process.getuid!() } = options
  const namespace = (id: string) => fs.readlinkSync(`${proc}/${id}/ns/pid`)
  const host = namespace(String(pid))
  // The parent and the start time are fields 4 and 22 of stat. The command name before them may hold spaces, so count from its closing bracket.
  const stat = (id: string) => {
    const text = fs.readFileSync(`${proc}/${id}/stat`, "utf8")
    const fields = text.slice(text.lastIndexOf(")") + 2).split(" ")
    return { parent: fields[1]!, started: Number(fields[19]) }
  }
  const read = (id: string): SanctuaryRootWork | null => {
    try {
      const what = rootWork(fs.readFileSync(`${proc}/${id}/cmdline`, "utf8").split("\0"))
      if (!what || fs.statSync(`${proc}/${id}`).uid !== uid || namespace(id) !== host) return null
      const { parent, started } = stat(id)
      return read(parent) ?? { pid: Number(id), what, started }
    } catch { return null } // it ended while being read
  }
  const mine = read(String(pid)) ?? { pid, started: stat(String(pid)).started }
  const before = (a: { pid: number; started: number }, b: { pid: number; started: number }) => a.started - b.started || a.pid - b.pid
  return fs.readdirSync(proc).filter((id) => /^[0-9]+$/u.test(id)).map(read)
    .filter((other): other is SanctuaryRootWork => other !== null && before(other, mine) < 0).sort(before)[0] ?? null
}

/** Refuses while older work on the authority is running. */
export function refuseBesideOlderSanctuaryRootWork(options?: SanctuaryRootWorkOptions): void {
  const older = olderSanctuaryRootWork(options)
  if (older) throw new Error(`${older.what} is already running (pid ${older.pid}); nothing was changed`)
}

/** Waits for older work on the authority to end, however long it takes: every step of it has its own time limit, and one that dies is gone from /proc. */
export async function waitForOlderSanctuaryRootWork(options?: SanctuaryRootWorkOptions, pollMs = 1_000): Promise<void> {
  let waitingFor: number | null = null
  for (let older = olderSanctuaryRootWork(options); older; older = olderSanctuaryRootWork(options)) {
    if (older.pid !== waitingFor) {
      waitingFor = older.pid
      emitNervesEvent({ component: "daemon", event: "daemon.sanctuary_root_work_waiting", message: "waiting for older work on the authority to end", meta: { pid: older.pid, what: older.what } })
    }
    await new Promise((resolve) => setTimeout(resolve, pollMs))
  }
}
