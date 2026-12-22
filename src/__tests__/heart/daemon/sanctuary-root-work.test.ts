import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { olderSanctuaryRootWork, refuseBesideOlderSanctuaryRootWork, waitForOlderSanctuaryRootWork } from "../../../heart/daemon/sanctuary-root-work"

const roots: string[] = []
afterEach(() => { for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true }) })

const LIFECYCLE = "/mnt/user/appdata/ouro-authority/package/dist/heart/daemon/sanctuary-authority-root-lifecycle.js"
const START = "/boot/config/custom/ouro-authority/start.sh"
type Fake = { cmd: string[]; started: number; ppid?: number; ns?: number }
const lifecycle = (started: number, ...args: string[]): Fake => ({ cmd: ["/usr/local/bin/node", LIFECYCLE, ...args], started })

/** A made-up /proc, in the shape the kernel writes: a command name may hold spaces and brackets. */
function procs(entries: Record<number, Fake>): string {
  const proc = fs.mkdtempSync(path.join(os.tmpdir(), "root-work-"))
  roots.push(proc)
  fs.mkdirSync(path.join(proc, "sys"))
  for (const [pid, { cmd, started, ppid = 0, ns = 1 }] of Object.entries(entries)) {
    fs.mkdirSync(path.join(proc, pid))
    fs.mkdirSync(path.join(proc, pid, "ns"))
    fs.symlinkSync(`pid:[${ns}]`, path.join(proc, pid, "ns", "pid"))
    fs.writeFileSync(path.join(proc, pid, "cmdline"), `${cmd.join("\0")}\0`)
    fs.writeFileSync(path.join(proc, pid, "stat"), `${pid} (no) de) S ${ppid} ${Array.from({ length: 17 }, () => "0").join(" ")} ${started} 0`)
  }
  return proc
}

describe("older work on the root authority", () => {
  it("lets the one that started first go on, and a tie to the lower pid", () => {
    const proc = procs({ 50: lifecycle(900, "upgrade", "sha256:a", "image"), 60: lifecycle(800, "upgrade-rollback"), 70: lifecycle(900, "repin-execution", "a", "b") })
    expect(olderSanctuaryRootWork({ proc, pid: 60 })).toBeNull()
    expect(olderSanctuaryRootWork({ proc, pid: 50 })).toMatchObject({ pid: 60, what: "a rollback" })
    fs.rmSync(path.join(proc, "60"), { recursive: true })
    expect(olderSanctuaryRootWork({ proc, pid: 50 })).toBeNull()
    expect(olderSanctuaryRootWork({ proc, pid: 70 })).toMatchObject({ pid: 50, what: "an upgrade" })
  })

  it("counts the keeper's boot from when start.sh begins, because the lifecycle keeps its start time", () => {
    const proc = procs({ 10: { cmd: ["/bin/sh", START, "--boot"], started: 100 }, 20: lifecycle(300, "upgrade-rollback") })
    expect(olderSanctuaryRootWork({ proc, pid: 20 })).toMatchObject({ pid: 10, what: "an authority boot" })
    const later = procs({ 10: lifecycle(100, "boot"), 20: lifecycle(300, "upgrade-rollback") })
    expect(olderSanctuaryRootWork({ proc: later, pid: 10 })).toBeNull()
    expect(olderSanctuaryRootWork({ proc: later, pid: 20 })).toMatchObject({ pid: 10 })
  })

  it("does not wait for its own wrapper, and judges a wrapped process by when its wrapper started", () => {
    const wrapped = lifecycle(150, "upgrade", "sha256:a", "image")
    const proc = procs({ 1: { cmd: ["timeout", "60", ...wrapped.cmd], started: 100 }, 2: { ...wrapped, ppid: 1 }, 3: lifecycle(120, "boot") })
    expect(olderSanctuaryRootWork({ proc, pid: 2 })).toBeNull()
    expect(olderSanctuaryRootWork({ proc, pid: 3 })).toMatchObject({ pid: 1 })
  })

  it("sees an authority installation, and ignores everything that doesn't change the authority", () => {
    const proc = procs({
      1: { cmd: ["node", "/x/deploy/unraid/docker-man-template-transaction.mjs", "authority-install"], started: 50 },
      2: { cmd: ["node", "/x/deploy/unraid/docker-man-template-transaction.mjs", "prepare"], started: 1 },
      3: lifecycle(1, "vault", "snapshot"),
      4: { cmd: ["/bin/sh", START], started: 1 },
      5: { cmd: ["sh", "-c", `node ${LIFECYCLE} boot`], started: 1 },
      6: { cmd: ["tail", LIFECYCLE], started: 1 },
      9: lifecycle(90, "boot"),
    })
    fs.mkdirSync(path.join(proc, "7"))
    expect(olderSanctuaryRootWork({ proc, pid: 9 })).toMatchObject({ pid: 1, what: "an authority installation" })
    fs.rmSync(path.join(proc, "1"), { recursive: true })
    expect(olderSanctuaryRootWork({ proc, pid: 9 })).toBeNull()
  })

  it("ignores another user's process", () => {
    const proc = procs({ 1: lifecycle(1, "boot"), 9: lifecycle(90, "upgrade-rollback") })
    expect(olderSanctuaryRootWork({ proc, pid: 9, uid: process.getuid!() + 1 })).toBeNull()
  })

  it("ignores root in a container, such as a sudo the Butler started", () => {
    const proc = procs({ 1: { ...lifecycle(1, "boot"), ns: 2 }, 9: lifecycle(90, "upgrade-rollback") })
    expect(olderSanctuaryRootWork({ proc, pid: 9 })).toBeNull()
  })

  it("refuses beside older work and says which, and goes on alone", () => {
    const proc = procs({ 1: lifecycle(1, "upgrade-rollback"), 9: lifecycle(90, "boot") })
    expect(() => refuseBesideOlderSanctuaryRootWork({ proc, pid: 9 })).toThrow("a rollback is already running (pid 1); nothing was changed")
    expect(() => refuseBesideOlderSanctuaryRootWork({ proc, pid: 1 })).not.toThrow()
  })

  it("waits until older work has ended, even when a second one follows the first", async () => {
    const proc = procs({ 1: lifecycle(1, "boot"), 2: lifecycle(2, "upgrade-rollback"), 9: lifecycle(90, "upgrade", "sha256:a", "image") })
    const done = vi.fn()
    const waiting = waitForOlderSanctuaryRootWork({ proc, pid: 9 }, 1).then(done)
    await new Promise((resolve) => setTimeout(resolve, 20))
    fs.rmSync(path.join(proc, "1"), { recursive: true })
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(done).not.toHaveBeenCalled()
    fs.rmSync(path.join(proc, "2"), { recursive: true })
    await waiting
    expect(done).toHaveBeenCalledOnce()
  })

  it("reads the real /proc unless told otherwise, and fails instead of guessing when there is none", () => {
    if (process.platform === "linux") expect(olderSanctuaryRootWork()).toBeNull()
    else expect(() => olderSanctuaryRootWork()).toThrow(/ENOENT/u)
  })
})
