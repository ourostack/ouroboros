import { createHash } from "node:crypto"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterAll, afterEach, describe, expect, it, vi } from "vitest"
import { BUTLER_RENAME_PREDECESSOR_MARKERS, SANCTUARY_KEEPER_BOOT_LINES, SanctuaryAuthorityRootLifecycle, predecessorExpectsPsycheMount, predecessorHasBundleSync, recordSanctuaryRootLifecycleFailure, runSanctuaryAuthorityRootCli, sanctuaryRootLifecycleFailureText } from "../../../heart/daemon/sanctuary-authority-root-lifecycle"
import * as rootWork from "../../../heart/daemon/sanctuary-root-work"
import { createLogger, type LogEvent } from "../../../nerves"
import { setRuntimeLogger } from "../../../nerves/runtime"

const host = vi.hoisted(() => ({ exec: vi.fn(), spawn: vi.fn(), cursor: vi.fn(), close: vi.fn() }))
const vault = vi.hoisted(() => vi.fn())
// Bulk temp-dir replays call fsyncSync ~9,000 times and open ~2,000 SQLite lease DBs; real disk barriers
// synchronously stall the event loop under shared CI shard load. Skip disk flushes and back per-path lease
// DBs with in-memory SQLite on disposable test trees by default, while a dedicated real-fsync test below
// sets realFsync = true to prove OS fsyncSync and on-disk SQLite durability work end-to-end.
const fsControl = vi.hoisted(() => ({ realFsync: false, fsyncCalls: 0 }))
const memoryDbs = vi.hoisted(() => new Map<string, { close(): void }>())
vi.mock("node:child_process", () => ({ execFileSync: host.exec, spawn: host.spawn }))
vi.mock("node:fs", async (original) => {
  const actual = await original<typeof fs>()
  return {
    ...actual,
    fsyncSync: (fd: number) => {
      fsControl.fsyncCalls += 1
      if (fsControl.realFsync) actual.fsyncSync(fd)
    },
  }
})
vi.mock("../../../heart/daemon/sanctuary-authority-vault-migration", () => ({ migrateSanctuaryAuthorityVault: vault }))
vi.mock("../../../mind/session-transaction", async (original) => ({ ...await original<typeof import("../../../mind/session-transaction")>() }))
vi.mock("../../../heart/sqlite", async (original) => {
  const actual = await original<typeof import("../../../heart/sqlite")>()
  return {
    ...actual,
    openDatabase: (filename: string, options?: Parameters<typeof actual.openDatabase>[1]) => {
      if (fsControl.realFsync) return actual.openDatabase(filename, options)
      let db = memoryDbs.get(filename) as ReturnType<typeof actual.openDatabase> | undefined
      if (!db) {
        db = actual.openDatabase(":memory:", options)
        memoryDbs.set(filename, db)
      }
      return new Proxy(db, {
        get(target, prop) {
          if (prop === "close") return () => target
          const value = Reflect.get(target, prop, target)
          return typeof value === "function" ? value.bind(target) : value
        },
      })
    },
  }
})
vi.mock("../../../senses/sanctuary-authority-resident", () => ({ openSanctuaryResidentAuthority: () => ({ cursorSnapshot: host.cursor, authorityTransport: { api: { stop: host.close } } }) }))
const roots: string[] = []
const digest = (value: string) => `sha256:${createHash("sha256").update(value).digest("hex")}`
const rootPath = "/mnt/user/appdata/ouro-authority"
const bundle = "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro"
const runtime = "/mnt/user/appdata/ouro-butler/runtime/.ouro-cli"
// #vault runs `sh -c "cp ... && exec node CLI vault <op>"`, so the operation is the last word of the final docker-run argument.
// The images whose ENTRYPOINT names the Butler `butler`; every other image names it `sanctuary`, as every image did before the rename.
const butlerImages = new Set<string>()
const entrypointOf = (imageId: string) => JSON.stringify(["node", "/opt/ouro/dist/heart/daemon/daemon-entry.js", "--package-managed-agent", butlerImages.has(imageId) ? "butler" : "sanctuary"])
const entrypointInspect = (args: readonly string[]) => args[0] === "image" && args[3] === "{{json .Config.Entrypoint}}"
const vaultOp = (args: readonly unknown[]): string => String(args.at(-1)).trim().split(/\s+/u).at(-1)!
const oldToken = "123:oldTokenabcdefghijklmnopqrstuvwxyz"
const installSteps = ["freeze-resident", "stage-authority", "verify-token-rotation", "transfer-cursor", "remove-resident-token", "start-gateway", "configure-resident", "start-resident", "verify-install"]
const rollbackSteps = ["freeze-resident", "retire-registrations", "reconcile-executions", "stop-gateway", "end-epoch", "restore-token-cursor", "restore-resident", "verify-rollback"]
// These cases replay whole transactions on a real temp filesystem and share a CPU with other test files.
// A bare "timed out in 5000ms" names no phase, so at 4.5s (inside vitest's unchanged 5s limit) this writes the
// phase marks and the worst event-loop stall seen so far to stderr, then keeps awaiting the body: the test still
// owns its work, and its budget is unchanged. It records bounded observations only: it cannot attribute a cause
// and cannot fire if the event loop is blocked synchronously. The completion report below records only elapsed time and that no watchdog line was written: it does not show the loop was blocked (the sampler can miss a final blocked interval), and a body that never completes emits nothing.
async function withPhaseReport<T>(label: string, body: (mark: (phase: string) => void) => Promise<T>): Promise<T> {
  const started = performance.now()
  const marks: string[] = []
  const mark = (phase: string) => { marks.push(`${phase}@${Math.round(performance.now() - started)}ms`) }
  let worstStall = 0
  let last = performance.now()
  const sampler = setInterval(() => { const now = performance.now(); worstStall = Math.max(worstStall, now - last - 25); last = now }, 25)
  let fired = false
  const watchdog = setTimeout(() => {
    fired = true
    process.stderr.write(`sanctuary lifecycle case still running at 4500ms (${label}); worst event-loop stall ${Math.round(worstStall)}ms; last phases: ${marks.slice(-6).join(", ") || "none"}\n`)
  }, 4_500)
  try { return await body(mark) } finally {
    clearInterval(sampler); clearTimeout(watchdog)
    // Written from the body's own completion when it ran past 4.5s without the watchdog line; bounded observation only.
    const elapsed = Math.round(performance.now() - started)
    if (elapsed > 4_500 && !fired) process.stderr.write(`sanctuary lifecycle case finished late with no 4500ms report (${label}): ${elapsed}ms; worst event-loop stall ${Math.round(worstStall)}ms; phases: ${marks.join(", ") || "none"}\n`)
  }
}
function alterDocker(mutate: (args: string[], value: string) => string) {
  const original = host.exec.getMockImplementation()!
  host.exec.mockImplementation((file, args, options) => {
    const value = original(file, args, options)
    return file === "/usr/bin/docker" ? mutate(args, value) : value
  })
}
async function transactionOptionsFor(f: ReturnType<typeof fixture>) {
  const module = await import("../../../../deploy/unraid/docker-man-template-transaction.mjs")
  const journalPath = f.p("/boot/config/custom/ouro-butler/docker-man-template-transaction.json")
  const targetPath = f.p("/boot/config/plugins/dockerMan/templates-user/my-ouro-butler.xml")
  const options = { targetPath, journalPath, expectedUid: process.getuid!(), expectedGid: process.getgid!(), waitForOlderWork: () => undefined, RootLifecycle: SanctuaryAuthorityRootLifecycle, rootLifecycleOptions: f.rootOptions }
  return { module, options, journalPath }
}
function resignTransactionJournal(journalPath: string): void {
  const { digest: _ignored, ...unsigned } = JSON.parse(fs.readFileSync(journalPath, "utf8"))
  fs.writeFileSync(journalPath, `${JSON.stringify({ ...unsigned, digest: digest(JSON.stringify(unsigned)) })}\n`, { mode: 0o600 })
}
async function transactionFixture(f: ReturnType<typeof fixture>) {
  const { module, options, journalPath } = await transactionOptionsFor(f)
  f.write("/source/sanctuary.xml", `<?xml version="1.0"?>\n<Container version="2"><Name>ouro-butler</Name><Repository>ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.816</Repository><TemplateURL>https://raw.githubusercontent.com/ourostack/ouroboros/main/deploy/unraid/sanctuary.xml</TemplateURL><Icon>https://raw.githubusercontent.com/ourostack/ouroboros/main/assets/ouroboros.png</Icon><WebUI/><Config Target="/run/ouro-authority" Type="Path" Mode="ro">/run/ouro-authority</Config></Container>`)
  f.write("/boot/config/plugins/dockerMan/templates-user/my-ouro-butler.xml", "old-template")
  fs.mkdirSync(path.dirname(journalPath), { recursive: true, mode: 0o700 })
  module.prepareDockerManTemplateTransaction({ ...f.transaction, sourceTemplatePath: f.p("/source/sanctuary.xml"), reviewedManifestDigest: digest("manifest"), canonicalVersionTag: "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.816" }, options)
  return { module, options, journalPath }
}
type DirectorySnapshot = {
  templatePrefix: string
  dirs: Array<{ rel: string; mode: number }>
  files: Array<{ rel: string; data: Buffer; mode: number; embedsPrefix: boolean }>
}
function snapshotDirectory(root: string): DirectorySnapshot {
  const dirs: DirectorySnapshot["dirs"] = []
  const files: DirectorySnapshot["files"] = []
  const walk = (dir: string) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      const rel = full.slice(root.length)
      const stat = fs.lstatSync(full)
      if (entry.isDirectory()) {
        dirs.push({ rel, mode: stat.mode & 0o7777 })
        walk(full)
      } else if (entry.isFile()) {
        const data = fs.readFileSync(full)
        files.push({ rel, data, mode: stat.mode & 0o7777, embedsPrefix: data.includes(root) })
      }
    }
  }
  walk(root)
  return { templatePrefix: root, dirs, files }
}
function materializeSnapshot(snapshot: DirectorySnapshot): string {
  const prefix = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "root-lifecycle-")))
  roots.push(prefix)
  for (const dir of snapshot.dirs) {
    const full = `${prefix}${dir.rel}`
    fs.mkdirSync(full, { mode: dir.mode })
    if ((dir.mode & 0o077) !== 0) fs.chmodSync(full, dir.mode)
  }
  for (const file of snapshot.files) {
    const full = `${prefix}${file.rel}`
    const data = file.embedsPrefix
      ? Buffer.from(file.data.toString("utf8").replaceAll(snapshot.templatePrefix, prefix), "utf8")
      : file.data
    fs.writeFileSync(full, data, { mode: file.mode })
    if ((file.mode & 0o077) !== 0) fs.chmodSync(full, file.mode)
  }
  return prefix
}
let preparedSnapshot: DirectorySnapshot | null = null
let installedSnapshot: DirectorySnapshot | null = null
function fixture(fromSnapshot?: { prefix: string; running: boolean; target: boolean; tokenPresent: boolean; currentToken?: string }) {
  const prefix = fromSnapshot ? fromSnapshot.prefix : fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "root-lifecycle-")))
  if (!fromSnapshot) roots.push(prefix)
  const p = (name: string) => `${prefix}${name}`
  const write = (name: string, value: unknown) => {
    fs.mkdirSync(path.dirname(p(name)), { recursive: true, mode: 0o700 })
    fs.writeFileSync(p(name), typeof value === "string" ? value : JSON.stringify(value), { mode: 0o600 })
  }
  const request = fromSnapshot
    ? JSON.parse(fs.readFileSync(p(`${rootPath}/request.json`), "utf8"))
    : {
        schemaVersion: 1, epochId: "fixture-epoch", botId: "123", ownerUserId: "42", ownerChatId: "42",
        packageDigest: digest("manifest"), nodeDigest: digest("node"), prlimitDigest: digest("prlimit"),
        setsidDigest: digest("setsid"), shellDigest: digest("shell"),
      }
  if (!fromSnapshot) {
    write(`${rootPath}/request.json`, request)
    write(`${bundle}/state/senses/telegram/offset.json`, { nextUpdateId: 87 })
  }
  let running = fromSnapshot ? fromSnapshot.running : true
  let target = fromSnapshot ? fromSnapshot.target : false
  let tokenPresent = fromSnapshot ? fromSnapshot.tokenPresent : true
  let currentToken = fromSnapshot?.currentToken ?? oldToken
  host.exec.mockImplementation((file: string, args: string[], options?: { input?: string }) => {
    if (file === "/usr/sbin/sysctl") return "fixture-boot"
    if (file === "/bin/ps") return "fixture-process-start"
    if (file.endsWith("/usr/local/bin/node") && args.includes("--retire-only")) {
      const epoch = JSON.parse(fs.readFileSync(p(`${rootPath}/epochs/fixture-epoch/epoch.json`), "utf8"))
      write(`${rootPath}/epochs/fixture-epoch/retirement.json`, { schemaVersion: 1, keyId: "fixture-epoch", publicKeyDigest: epoch.publicKeyDigest, quiescent: true, cursor: 91 })
      return ""
    }
    expect(file).toBe("/usr/bin/docker")
    if (entrypointInspect(args)) return entrypointOf(args[4]!)
    if (args[0] === "container") return JSON.stringify({ name: "/jellyfin", containerId: "1".repeat(64), imageId: digest("jellyfin"), state: "running", restartCount: 0 })
    if (args[0] === "ps") return JSON.stringify({ Names: "ouro-butler" }) + "\n"
    if (args[0] === "inspect") return JSON.stringify([{
      Name: "/ouro-butler", Image: digest(target ? "new-image" : "old-image"), State: { Running: running, Health: { Status: "healthy" } },
      Config: { User: "10001:10001", Env: [] },
      Mounts: [{ Source: bundle, Destination: "/home/ouro/AgentBundles/sanctuary.ouro" }, ...(target ? [{ Source: "/run/ouro-authority", Destination: "/run/ouro-authority", RW: false }] : [])],
    }])
    if (args[0] === "stop") { running = false; return "" }
    if (args[0] === "update") return ""
    if (args[0] === "start") { running = true; return "" }
    if (args[0] === "run") {
      // #vault now runs `sh -c "cp ... && exec node CLI vault <op>"`, so the
      // operation is the last word of the final command argument.
      const operation = String(args.at(-1)).trim().split(/\s+/u).at(-1)
      if (operation === "presence") return JSON.stringify({ tokenPresent })
      if (operation === "remove") { tokenPresent = false; return JSON.stringify({ tokenAbsent: true }) }
      if (operation === "restore") { tokenPresent = true; currentToken = JSON.parse(options!.input!).token; return JSON.stringify({ restored: true }) }
      return JSON.stringify({ token: currentToken, botId: "123", ownerUserId: "42", ownerChatId: "42" })
    }
    throw new Error(`unexpected command ${args.join(" ")}`)
  })
  const transaction = { targetImageId: digest("new-image"), rollbackImageId: digest("old-image") }
  const rootOptions = { prefix, expectedUid: process.getuid!(), expectedGid: process.getgid!(), socketGroupId: process.getgid!() }
  const lifecycle = new SanctuaryAuthorityRootLifecycle(transaction, rootOptions)
  if (!fromSnapshot) {
    write("/var/lib/docker/unraid-autostart", "jellyfin 0\nunrelated 5\n")
    fs.chmodSync(p("/var/lib/docker/unraid-autostart"), 0o644)
  }
  function staged() {
    const files = Object.fromEntries([
      "dist/heart/daemon/sanctuary-telegram-authority-entry.js",
      "dist/heart/daemon/sanctuary-host-supervisor-entry.js",
      "dist/heart/daemon/sanctuary-authority-root-lifecycle.js",
      "deploy/unraid/sanctuary-host-launcher.sh",
      "deploy/unraid/sanctuary-authority-service.sh",
    ].map((name) => {
      write(`${rootPath}/incoming-package/${name}`, name)
      fs.chmodSync(p(`${rootPath}/incoming-package/${name}`), 0o700)
      return [name, { digest: digest(name), mode: 0o700 }]
    }))
    const manifest = JSON.stringify({ schemaVersion: 1, files })
    write(`${rootPath}/package-manifest.json`, manifest)
    request.packageDigest = digest(manifest)
    for (const [file, bytes] of [["/usr/local/bin/node", "node"], ["/usr/bin/prlimit", "prlimit"], ["/usr/bin/setsid", "setsid"], ["/bin/sh", "shell"]]) {
      write(file!, bytes!)
      fs.chmodSync(p(file!), 0o755)
    }
    write("/boot/config/go", "#!/bin/sh\n# preserve unrelated boot state\n")
    for (const name of ["cgroup.controllers", "cgroup.subtree_control"]) write(`/sys/fs/cgroup/ouro-authority/${name}`, "cpu memory pids")
    write("/sys/fs/cgroup/ouro-authority/cgroup.type", "domain")
    write("/sys/fs/cgroup/ouro-authority/cgroup.procs", "")
    write("/proc/self/mountinfo", `1 0 0:1 / ${prefix} rw - rootfs rootfs rw\n2 1 0:2 / ${p("/sys/fs/cgroup")} rw - cgroup2 cgroup rw\n`)
    write(`${rootPath}/request.json`, request)
    return new SanctuaryAuthorityRootLifecycle(transaction, { prefix, expectedUid: process.getuid!(), expectedGid: process.getgid!(), socketGroupId: process.getgid!() })
  }
  return { lifecycle, request, write, p, staged, rootOptions, transaction, getState: () => ({ running, target, tokenPresent, currentToken }), setRunning: (value: boolean) => { running = value }, createTarget: () => { target = true; running = false }, createRollback: () => { target = false; running = false } }
}
function attachPreparedMocks(f: ReturnType<typeof fixture>, lifecycle: SanctuaryAuthorityRootLifecycle) {
  vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
  const epochRoot = `${rootPath}/epochs/fixture-epoch`
  const epoch = JSON.parse(fs.readFileSync(f.p(`${epochRoot}/epoch.json`), "utf8"))
  host.cursor.mockResolvedValue({ keyId: "fixture-epoch", botId: "123", publicKeyDigest: epoch.publicKeyDigest, cursor: 87 })
  const publish = () => {
    f.write(`${epochRoot}/authority.lock`, "45678")
    f.write("/proc/45678/status", `Uid:\t${process.getuid!()}\t${process.getuid!()}\t${process.getuid!()}\t${process.getuid!()}\n`)
    f.write("/proc/45678/cmdline", `${f.p("/usr/local/bin/node")}\0${f.p(`${rootPath}/package/dist/heart/daemon/sanctuary-telegram-authority-entry.js`)}\0--config\0${f.p(`${rootPath}/active.json`)}\0`)
    f.write(`${epochRoot}/readiness.json`, { status: "ready", botId: "123", publicKeyDigest: epoch.publicKeyDigest })
  }
  host.spawn.mockImplementation(() => { publish(); return { unref: vi.fn(), once: vi.fn() } })
  return { ...f, lifecycle, epochRoot, epoch, publish }
}
async function preparedFixture(fresh = false) {
  if (!fresh && preparedSnapshot) {
    const f = fixture({ prefix: materializeSnapshot(preparedSnapshot), running: false, target: false, tokenPresent: false })
    return attachPreparedMocks(f, f.lifecycle)
  }
  const f = fixture()
  const lifecycle = f.staged()
  f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
  vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
  for (const step of ["freeze-resident", "stage-authority", "verify-token-rotation", "transfer-cursor", "remove-resident-token"]) await lifecycle.effect(step).apply()
  if (!preparedSnapshot) preparedSnapshot = snapshotDirectory(f.rootOptions.prefix)
  return attachPreparedMocks(f, lifecycle)
}
async function installedStoppedGatewayFixture() {
  if (installedSnapshot) {
    const f = fixture({ prefix: materializeSnapshot(installedSnapshot), running: true, target: true, tokenPresent: false })
    return attachPreparedMocks(f, f.lifecycle)
  }
  const f = await preparedFixture()
  await f.lifecycle.effect("start-gateway").apply()
  f.createTarget()
  for (const step of ["configure-resident", "start-resident", "verify-install"]) await f.lifecycle.effect(step).apply()
  fs.rmSync(f.p("/proc/45678"), { recursive: true })
  installedSnapshot = snapshotDirectory(f.rootOptions.prefix)
  return f
}
afterEach(() => { fsControl.realFsync = false; fsControl.fsyncCalls = 0; for (const db of memoryDbs.values()) db.close(); memoryDbs.clear(); butlerImages.clear(); vi.useRealTimers(); vi.restoreAllMocks(); vi.resetAllMocks() })
// Each test gets a unique mkdtempSync prefix; defer recursive tree removal to afterAll so slow
// recursive rmSync calls on busy CI disks cannot consume any individual test's 5s budget.
afterAll(() => { for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true }) }, 30_000)
describe("fixed root installation effects", () => {
  it("flushes private writes, unlinks, and turn leases with real OS fsyncSync", async () => {
    fsControl.realFsync = true
    fsControl.fsyncCalls = 0
    const f = fixture()
    await f.lifecycle.effect("freeze-resident").apply()
    const afterWrites = fsControl.fsyncCalls
    expect(afterWrites).toBeGreaterThanOrEqual(4)
    f.write(`${rootPath}/activation.json`, { ...f.transaction, state: "active", epochId: f.request.epochId })
    await f.lifecycle.effect("rollback:freeze-resident").apply()
    expect(fsControl.fsyncCalls).toBeGreaterThan(afterWrites)
    expect(fs.existsSync(f.p(`${rootPath}/activation.json`))).toBe(false)
  })

  it("refreshes only explicitly reviewed execution pins and preserves authority, cursor and owner state", async () => {
    const f = await installedStoppedGatewayFixture()
    const beforeRequest = JSON.parse(fs.readFileSync(f.p(`${rootPath}/request.json`), "utf8"))
    const beforeConfig = JSON.parse(fs.readFileSync(f.p(`${rootPath}/active.json`), "utf8"))
    const retained = ["epoch.json", "issuer.pem", "current-token", "agent/authority/telegram-state.json"]
    const before = retained.map(name => fs.readFileSync(f.p(`${f.epochRoot}/${name}`), "utf8"))
    f.write("/usr/bin/prlimit", "reviewed-prlimit")
    f.write("/usr/bin/setsid", "reviewed-setsid")
    for (const name of ["executions", "supervisors"]) fs.mkdirSync(f.p(`${f.epochRoot}/${name}`), { mode: 0o700 })
    host.spawn.mockClear()
    host.exec.mockClear()
    const pins = [digest("reviewed-prlimit"), digest("reviewed-setsid")] as const
    f.lifecycle.repinExecution(...pins)
    f.lifecycle.repinExecution(...pins)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/request.json`), "utf8"))).toEqual({ ...beforeRequest, prlimitDigest: pins[0], setsidDigest: pins[1] })
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/active.json`), "utf8"))).toEqual({ ...beforeConfig, hostPrlimitDigest: pins[0], hostSetsidDigest: pins[1] })
    expect(retained.map(name => fs.readFileSync(f.p(`${f.epochRoot}/${name}`), "utf8"))).toEqual(before)
    expect(host.spawn).not.toHaveBeenCalled()
    expect(host.exec).not.toHaveBeenCalled()
  })

  it.each(["live", "journal", "executions", "supervisors", "cgroup", "digest", "hash", "request", "config"])("refuses execution re-pinning with %s ambiguity before writing", async (fault) => {
    const f = await installedStoppedGatewayFixture()
    if (fault === "live") f.publish()
    if (fault === "journal") f.write("/boot/config/custom/ouro-butler/docker-man-template-transaction.json", "pending")
    if (fault === "executions" || fault === "supervisors") f.write(`${f.epochRoot}/${fault}/unresolved`, "pending")
    if (fault === "cgroup") fs.mkdirSync(f.p("/sys/fs/cgroup/ouro-authority/unresolved"))
    if (fault === "request") f.write(`${rootPath}/request.json`, { ...f.request, prlimitDigest: digest("concurrent request") })
    if (fault === "config") {
      const config = JSON.parse(fs.readFileSync(f.p(`${rootPath}/active.json`), "utf8"))
      f.write(`${rootPath}/active.json`, { ...config, ownerUserId: "43" })
    }
    const before = ["/request.json", "/active.json"].map(name => fs.readFileSync(f.p(`${rootPath}${name}`), "utf8"))
    expect(() => f.lifecycle.repinExecution(fault === "digest" ? "bad" : fault === "hash" ? digest("not current") : f.request.prlimitDigest, f.request.setsidDigest)).toThrow()
    expect(["/request.json", "/active.json"].map(name => fs.readFileSync(f.p(`${rootPath}${name}`), "utf8"))).toEqual(before)
  })

  it("retries interrupted execution-pin publication without changing its reviewed values", async () => {
    const f = await installedStoppedGatewayFixture()
    f.write("/usr/bin/prlimit", "reviewed-prlimit")
    const rename = fs.renameSync
    const failure = vi.spyOn(fs, "renameSync").mockImplementation((source, destination) => {
      if (destination === f.p(`${rootPath}/active.json`)) throw new Error("interrupted config write")
      return rename(source, destination)
    })
    const pins = [digest("reviewed-prlimit"), f.request.setsidDigest] as const
    expect(() => f.lifecycle.repinExecution(...pins)).toThrow("interrupted config write")
    failure.mockRestore()
    new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions).repinExecution(...pins)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/active.json`), "utf8")).hostPrlimitDigest).toBe(pins[0])
  })

  it.each(["/usr/bin/prlimit", "/usr/bin/setsid"])("boots and retires the installed gateway after %s changes without executing it", async (primitive) => {
    const f = await preparedFixture()
    await f.lifecycle.effect("start-gateway").apply()
    f.createTarget()
    for (const step of ["configure-resident", "start-resident", "verify-install"]) await f.lifecycle.effect(step).apply()
    f.write(primitive, "updated by the OS")
    for (let cycle = 0; cycle < 2; cycle++) {
      fs.rmSync(f.p("/proc/45678"), { recursive: true })
      await expect(f.lifecycle.boot()).resolves.toBe(true)
      expect(host.spawn).toHaveBeenLastCalledWith(f.p("/usr/local/bin/node"), [
        f.p(`${rootPath}/package/dist/heart/daemon/sanctuary-telegram-authority-entry.js`), "--config", f.p(`${rootPath}/active.json`),
      ], expect.objectContaining({ detached: true }))
    }
    await f.lifecycle.effect("rollback:freeze-resident").apply()
    fs.rmSync(f.p("/proc/45678"), { recursive: true })
    await f.lifecycle.effect("rollback:retire-registrations").apply()
    expect(JSON.parse(fs.readFileSync(f.p(`${f.epochRoot}/retirement.json`), "utf8")).quiescent).toBe(true)
  })

  it("retires a staged pre-epoch migration after execution primitives change", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
    await lifecycle.effect("freeze-resident").apply()
    await lifecycle.effect("stage-authority").apply()
    f.write("/usr/bin/prlimit", "updated by the OS")
    await lifecycle.effect("rollback:retire-registrations").apply()
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/retirement.json`), "utf8")).quiescent).toBe(true)
  })

  it("publishes the boot hook through a safe public boot parent without weakening private state parents", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    fs.chmodSync(f.p("/boot/config"), 0o755)
    await lifecycle.effect("stage-authority").apply()
    expect(fs.statSync(f.p("/boot/config")).mode & 0o777).toBe(0o755)
    expect(fs.readFileSync(f.p("/boot/config/go"), "utf8")).toContain("# ouro-authority")
    fs.chmodSync(f.p("/boot/config"), 0o777)
    fs.writeFileSync(f.p("/boot/config/go"), "#!/bin/sh\n")
    await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow(/parent/u)
  })

  it("retires the current epoch when re-enable is interrupted before replacing the predecessor configuration", async () => {
    const f = await preparedFixture()
    for (const step of rollbackSteps.slice(0, 6)) await f.lifecycle.effect(`rollback:${step}`).apply()
    f.request.epochId = "second-epoch"
    f.write(`${rootPath}/request.json`, f.request)
    f.write(`${rootPath}/incoming-token`, "123:thirdTokenabcdefghijklmnopqrstuvwxyz")
    vi.mocked(fetch).mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("newToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("newToken") ? 401 : 200 }))
    const lifecycle = new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)
    await lifecycle.effect("freeze-resident").apply()
    const original = host.exec.getMockImplementation()!
    host.exec.mockImplementation((file, args, options) => {
      if (args.includes("--retire-only")) {
        const config = JSON.parse(fs.readFileSync(args[args.indexOf("--config") + 1], "utf8"))
        expect(config.keyId).toBe("second-epoch")
        expect(fs.existsSync(config.tokenPath)).toBe(true)
        fs.writeFileSync(path.join(config.epochRoot, "retirement.json"), JSON.stringify({ schemaVersion: 1, keyId: config.keyId, publicKeyDigest: config.publicKeyDigest, quiescent: true, cursor: 91 }), { mode: 0o600 })
        return ""
      }
      return original(file, args, options)
    })
    await lifecycle.effect("rollback:retire-registrations").apply()
    expect(await lifecycle.effect("rollback:retire-registrations").readback()).toBe(lifecycle.effect("rollback:retire-registrations").afterDigest)
  })
  it("accepts legitimate rollback cursor progress but never rewinds or accepts regression", async () => {
    const f = await preparedFixture()
    for (const step of rollbackSteps.slice(0, 6)) await f.lifecycle.effect(`rollback:${step}`).apply()
    f.createRollback()
    await f.lifecycle.effect("rollback:restore-resident").apply()
    const offset = `${bundle}/state/senses/telegram/offset.json`
    f.write(offset, { nextUpdateId: 92 })
    await f.lifecycle.effect("rollback:verify-rollback").apply()
    expect(await f.lifecycle.effect("rollback:verify-rollback").readback()).toBe(f.lifecycle.effect("rollback:verify-rollback").afterDigest)
    await expect(f.lifecycle.effect("rollback:restore-token-cursor").apply()).rejects.toThrow(/stopped/u)
    expect(JSON.parse(fs.readFileSync(f.p(offset), "utf8")).nextUpdateId).toBe(92)
    f.write(offset, { nextUpdateId: 90 })
    await expect(f.lifecycle.effect("rollback:verify-rollback").apply()).rejects.toThrow(/rollback/u)
  })
  it.each([4_396_757, 8_388_609])("keeps a separate bounded capacity for a complete package manifest of %i bytes", async (size) => {
    const f = fixture()
    f.staged()
    const manifestPath = `${rootPath}/package-manifest.json`
    const original = fs.readFileSync(f.p(manifestPath), "utf8")
    const manifest = original.padEnd(size, " ")
    f.write(manifestPath, manifest)
    f.request.packageDigest = digest(manifest)
    f.write(`${rootPath}/request.json`, f.request)
    const lifecycle = new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)
    await lifecycle.effect("freeze-resident").apply()
    if (size <= 8_388_608) {
      await lifecycle.effect("stage-authority").apply()
      expect(await lifecycle.effect("stage-authority").readback()).toBe(lifecycle.effect("stage-authority").afterDigest)
    } else {
      await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow("Sanctuary root lifecycle private file is unsafe")
    }
  })
  it.each([0o644, 0o700, 0o755])("preserves go-script mode %i under a private umask and refuses unsafe boot metadata", async (mode) => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    fs.chmodSync(f.p("/boot/config/go"), mode)
    const mask = process.umask(0o077)
    try { await lifecycle.effect("stage-authority").apply() } finally { process.umask(mask) }
    expect(fs.statSync(f.p("/boot/config/go")).mode & 0o777).toBe(mode)
    expect(await lifecycle.effect("stage-authority").readback()).toBe(lifecycle.effect("stage-authority").afterDigest)
    fs.chmodSync(f.p("/boot/config/go"), 0o777)
    await expect(lifecycle.effect("stage-authority").readback()).rejects.toThrow(/boot/u)
    expect(fs.statSync(f.p("/boot/config/go")).mode & 0o777).toBe(0o777)
  })
  it("emits a non-secret audit event for the bound root lifecycle", () => {
    const events: LogEvent[] = []
    setRuntimeLogger(createLogger({ sinks: [(event) => { events.push(event) }] }))
    try {
      fixture()
      expect(events).toContainEqual(expect.objectContaining({ event: "daemon.sanctuary_root_lifecycle_loaded", meta: { epochId: "fixture-epoch", targetImageId: digest("new-image") } }))
      expect(JSON.stringify(events)).not.toContain(oldToken)
    } finally { setRuntimeLogger(null) }
  })
  it("drives install, activation, retirement and restoration through the actual CLI without replaying historical steps", async () => {
    const f = await preparedFixture()
    const tx = await transactionFixture(f)
    const write = vi.fn()
    await expect(tx.module.runDockerManTemplateTransactionCli(["authority-activate"], tx.options, write)).rejects.toThrow(/installation must finish/u)
    await expect(tx.module.runDockerManTemplateTransactionCli(["authority-restore"], tx.options, write)).rejects.toThrow(/retirement must finish/u)
    await tx.module.runDockerManTemplateTransactionCli(["authority-install"], tx.options, write)
    f.createTarget()
    await tx.module.runDockerManTemplateTransactionCli(["authority-activate"], tx.options, write)
    await tx.module.runDockerManTemplateTransactionCli(["authority-install"], tx.options, write)
    await tx.module.runDockerManTemplateTransactionCli(["authority-activate"], tx.options, write)
    expect(host.exec.mock.calls.filter((call) => call[1][0] === "start")).toHaveLength(1)
    vi.spyOn(process, "kill").mockImplementation((_pid, signal) => {
      if (signal === "SIGUSR2") {
        f.write(`${f.epochRoot}/retirement.json`, { schemaVersion: 1, keyId: f.epoch.epochId, publicKeyDigest: f.epoch.publicKeyDigest, cursor: 91, quiescent: true })
        fs.rmSync(f.p("/proc/45678"), { recursive: true })
      }
      return true
    })
    await tx.module.runDockerManTemplateTransactionCli(["authority-retire"], tx.options, write)
    await tx.module.runDockerManTemplateTransactionCli(["authority-retire"], tx.options, write)
    f.createRollback()
    await tx.module.runDockerManTemplateTransactionCli(["authority-restore"], tx.options, write)
    await tx.module.runDockerManTemplateTransactionCli(["authority-restore"], tx.options, write)
    expect(JSON.parse(write.mock.calls.at(-1)![0]).state).toBe("retired")
    await expect(tx.module.runDockerManTemplateTransactionCli(["authority-install"], tx.options, write)).rejects.toThrow(/retired/u)
    await expect(tx.module.runDockerManTemplateTransactionCli(["authority-unknown"], tx.options, write)).rejects.toThrow(/operation/u)
    fs.unlinkSync(tx.journalPath)
    await expect(tx.module.runDockerManTemplateTransactionCli(["authority-install"], tx.options, write)).rejects.toThrow(/prepared deployment/u)
  })
  it("retires through the CLI after interruption before an incoming token was available", async () => {
    const f = fixture()
    f.staged()
    const tx = await transactionFixture(f)
    await expect(tx.module.runDockerManTemplateTransactionCli(["authority-install"], tx.options, () => undefined)).rejects.toThrow(/ENOENT/u)
    f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
    await tx.module.runDockerManTemplateTransactionCli(["authority-retire"], tx.options, () => undefined)
    expect(JSON.parse(fs.readFileSync(tx.journalPath, "utf8")).authority.cancelled).toHaveLength(1)
    expect(host.spawn).not.toHaveBeenCalled()
  })
  it("returns the restored offset to uid/gid 10001 at the production root boundary", async () => {
    const f = await preparedFixture()
    for (const step of rollbackSteps.slice(0, 5)) await f.lifecycle.effect(`rollback:${step}`).apply()
    const lstat = fs.lstatSync, fstat = fs.fstatSync
    vi.spyOn(fs, "lstatSync").mockImplementation(((file, options) => Object.assign(lstat(file, options), { uid: 0, gid: 0 })) as typeof fs.lstatSync)
    vi.spyOn(fs, "fstatSync").mockImplementation(((fd, options) => Object.assign(fstat(fd, options), { uid: 0, gid: 0 })) as typeof fs.fstatSync)
    vi.spyOn(process, "getuid").mockReturnValue(0)
    vi.spyOn(process, "getgid").mockReturnValue(0)
    const chown = vi.spyOn(fs, "chownSync").mockImplementation(() => undefined)
    const lifecycle = new SanctuaryAuthorityRootLifecycle(f.transaction, { ...f.rootOptions, expectedUid: 0, expectedGid: 0 })
    await lifecycle.effect("rollback:restore-token-cursor").apply()
    expect(chown).toHaveBeenCalledWith(f.p(`${bundle}/state/senses/telegram/offset.json`), 10001, 10001)
  })
  it("dispatches root-only CLI vault operations through private stdin/stdout and refuses all other arguments", async () => {
    vi.spyOn(process, "getuid").mockReturnValue(10001)
    await expect(runSanctuaryAuthorityRootCli(["vault", "snapshot"])).rejects.toMatchObject({ code: "needs-root" })
    vi.mocked(process.getuid!).mockReturnValue(0)
    vi.spyOn(process, "getgid").mockReturnValue(10001)
    await expect(runSanctuaryAuthorityRootCli(["vault", "snapshot"])).rejects.toThrow(/root/u)
    vi.mocked(process.getgid!).mockReturnValue(0)
    for (const args of [[], ["unexpected"], ["boot", "extra"], ["other", "two"], ["repin-execution"], ["repin-execution", digest("one")], ["repin-execution", digest("one"), digest("two"), "extra"]]) await expect(runSanctuaryAuthorityRootCli(args)).rejects.toMatchObject({ code: "usage", message: expect.stringMatching(/Usage/u) })
    const output = vi.spyOn(process.stdout, "write").mockReturnValue(true)
    vault.mockResolvedValue({ tokenPresent: false })
    await runSanctuaryAuthorityRootCli(["vault", "presence"])
    expect(output).toHaveBeenCalledWith('{"tokenPresent":false}\n')
    const read = fs.readFileSync
    vi.spyOn(fs, "readFileSync").mockImplementation(((file, options) => file === 0 ? '{"fixture":"private"}' : read(file, options)) as typeof fs.readFileSync)
    await runSanctuaryAuthorityRootCli(["vault", "restore"], () => undefined)
    expect(vault).toHaveBeenLastCalledWith("restore", { fixture: "private" })
  })

  it("refuses a bare vault removal and admits it only from inside the install transaction", async () => {
    fixture()
    vi.spyOn(process, "getuid").mockReturnValue(0)
    vi.spyOn(process, "getgid").mockReturnValue(0)
    const previous = process.env.OURO_AUTHORITY_REMOVE_INTERLOCK
    delete process.env.OURO_AUTHORITY_REMOVE_INTERLOCK
    try {
      await expect(runSanctuaryAuthorityRootCli(["vault", "remove"], () => undefined)).rejects.toMatchObject({ code: "outside-install", message: expect.stringMatching(/only inside the authority install transaction/u) })
      expect(vault).not.toHaveBeenCalledWith("remove", undefined)

      process.env.OURO_AUTHORITY_REMOVE_INTERLOCK = "epoch-under-test"
      vault.mockResolvedValue({ tokenAbsent: true })
      await runSanctuaryAuthorityRootCli(["vault", "remove"], () => undefined)
      expect(vault).toHaveBeenLastCalledWith("remove", undefined)
    } finally {
      if (previous === undefined) delete process.env.OURO_AUTHORITY_REMOVE_INTERLOCK
      else process.env.OURO_AUTHORITY_REMOVE_INTERLOCK = previous
    }
  })
  it("refuses a boot or repin beside older root work, and constructs the root default owner only with an activation", async () => {
    const f = fixture()
    const boot = vi.spyOn(SanctuaryAuthorityRootLifecycle.prototype, "boot").mockResolvedValue(true)
    const repin = vi.spyOn(SanctuaryAuthorityRootLifecycle.prototype, "repinExecution").mockImplementation(() => undefined)
    const refuse = vi.spyOn(rootWork, "refuseBesideOlderSanctuaryRootWork").mockImplementation(() => undefined)
    vi.spyOn(process, "getuid").mockReturnValue(0)
    vi.spyOn(process, "getgid").mockReturnValue(0)
    const exists = fs.existsSync
    const existsMock = vi.spyOn(fs, "existsSync").mockImplementation((file) => String(file) === `${rootPath}/activation.json` ? false : exists(file))
    await runSanctuaryAuthorityRootCli(["boot"])
    await expect(runSanctuaryAuthorityRootCli(["repin-execution", digest("prlimit"), digest("setsid")])).rejects.toMatchObject({ code: "not-active", message: expect.stringMatching(/not active/u) })
    expect(boot).not.toHaveBeenCalled()
    existsMock.mockRestore()
    f.write(`${rootPath}/activation.json`, f.transaction)
    const lstat = fs.lstatSync, open = fs.openSync, read = fs.readFileSync, realpath = fs.realpathSync, fstat = fs.fstatSync
    const mapped = (file: fs.PathLike) => String(file).startsWith(rootPath) ? f.p(String(file)) : file
    vi.spyOn(fs, "existsSync").mockImplementation((file) => exists(mapped(file)))
    vi.spyOn(fs, "lstatSync").mockImplementation(((file, options) => Object.assign(lstat(mapped(file), options), { uid: 0, gid: 0 })) as typeof fs.lstatSync)
    vi.spyOn(fs, "openSync").mockImplementation((file, flags, mode) => open(mapped(file), flags, mode))
    vi.spyOn(fs, "fstatSync").mockImplementation(((fd, options) => Object.assign(fstat(fd, options), { uid: 0, gid: 0 })) as typeof fs.fstatSync)
    vi.spyOn(fs, "realpathSync").mockImplementation(((file, options) => String(file).startsWith(rootPath) ? file : realpath(file, options)) as typeof fs.realpathSync)
    vi.spyOn(fs, "readFileSync").mockImplementation(((file, options) => read(typeof file === "number" ? file : mapped(file), options)) as typeof fs.readFileSync)
    await runSanctuaryAuthorityRootCli(["boot"])
    expect(boot).toHaveBeenCalledOnce()
    const write = vi.fn()
    await runSanctuaryAuthorityRootCli(["repin-execution", digest("prlimit"), digest("setsid")], write)
    expect(repin).toHaveBeenCalledWith(digest("prlimit"), digest("setsid"))
    expect(write).toHaveBeenCalledWith('{"repinned":true,"gatewayRestartRequired":true}\n')
    refuse.mockImplementation(() => { throw new Error("an upgrade is already running") })
    await expect(runSanctuaryAuthorityRootCli(["boot"])).rejects.toThrow(/already running/u)
    await expect(runSanctuaryAuthorityRootCli(["repin-execution", digest("prlimit"), digest("setsid")])).rejects.toThrow(/already running/u)
    expect(boot).toHaveBeenCalledOnce()
    expect(repin).toHaveBeenCalledOnce()
  })
  it("preserves unrelated running containers and refuses rollback before the token and health are restored", async () => {
    const f = await preparedFixture()
    const original = host.exec.getMockImplementation()!
    host.exec.mockImplementation((file, args, options) => {
      if (args[0] === "ps") return `${original(file, args, options)}{"Names":"unrelated"}\n`
      if (args[0] === "inspect" && args[1] === "unrelated") return JSON.stringify([{ Name: "/unrelated", Mounts: [{ Source: "/unrelated" }] }])
      return original(file, args, options)
    })
    await f.lifecycle.effect("freeze-resident").apply()
    await expect(f.lifecycle.effect("rollback:restore-resident").apply()).rejects.toThrow(/incomplete/u)
    await expect(f.lifecycle.effect("rollback:verify-rollback").apply()).rejects.toThrow(/readback/u)
    f.publish()
    f.createTarget()
    await f.lifecycle.effect("configure-resident").apply()
    await f.lifecycle.effect("start-resident").apply()
    await f.lifecycle.effect("start-resident").apply()
    expect(host.exec.mock.calls.filter((call) => call[1][0] === "start")).toHaveLength(1)
  })
  it("refuses re-enable until the predecessor epoch is retired and handed off", async () => {
    const f = await preparedFixture()
    f.request.epochId = "second-epoch"
    f.write(`${rootPath}/request.json`, f.request)
    const next = new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)
    await expect(next.effect("freeze-resident").apply()).rejects.toThrow(/previous epoch/u)
  })
  it("does not accept a wrong vault snapshot or an unpersisted restoration as a successful token handoff", async () => {
    const f = await preparedFixture()
    for (const step of rollbackSteps.slice(0, 5)) await f.lifecycle.effect(`rollback:${step}`).apply()
    const original = host.exec.getMockImplementation()!
    alterDocker((args, value) => vaultOp(args) === "snapshot" ? value.replace(/"token":"[^"]*"/u, '"token":"123:wrongTokenabcdefghijklmnopqrstuvwxyz"') : value)
    await expect(f.lifecycle.effect("rollback:restore-token-cursor").apply()).rejects.toThrow(/readback/u)
    host.exec.mockImplementation(original)
    await f.lifecycle.effect("rollback:restore-token-cursor").apply()
    fs.unlinkSync(f.p(`${f.epochRoot}/restored.json`))
    alterDocker((args, value) => vaultOp(args) === "snapshot" ? value.replace(/"token":"[^"]*"/u, '"token":"123:wrongTokenabcdefghijklmnopqrstuvwxyz"') : value)
    await expect(f.lifecycle.effect("rollback:restore-token-cursor").apply()).rejects.toThrow(/identity/u)
  })
  const allRecoverySteps = [...installSteps, ...rollbackSteps.map((step) => `rollback:${step}`)]
  const recoverySnapshots = new Map<string, { dir: DirectorySnapshot; state: ReturnType<ReturnType<typeof fixture>["getState"]>; rollbackStarted: boolean }>()
  it.each(allRecoverySteps)("recovers the concrete %s side effect after interruption without a second mutation", (interrupted) => withPhaseReport(`recovery ${interrupted}`, async (mark) => {
    const saved = recoverySnapshots.get(interrupted)
    let f: Awaited<ReturnType<typeof preparedFixture>>
    let tx: Awaited<ReturnType<typeof transactionFixture>>
    let rollbackStarted = false
    const startIndex = saved ? allRecoverySteps.indexOf(interrupted) : 0
    const mockRetirementKill = (target: Awaited<ReturnType<typeof preparedFixture>>) => {
      // Model root retirement signals without signalling a host process.
      vi.spyOn(process, "kill").mockImplementation((_pid, signal) => {
        if (signal === "SIGUSR2") {
          target.write(`${target.epochRoot}/retirement.json`, { schemaVersion: 1, keyId: target.epoch.epochId, publicKeyDigest: target.epoch.publicKeyDigest, cursor: 91, quiescent: true })
          fs.rmSync(target.p("/proc/45678"), { recursive: true })
        }
        return true
      })
    }
    if (saved) {
      const base = fixture({ prefix: materializeSnapshot(saved.dir), ...saved.state })
      f = attachPreparedMocks(base, base.lifecycle)
      mark("prepared")
      tx = await transactionOptionsFor(f)
      resignTransactionJournal(tx.journalPath)
      mark("transaction")
      rollbackStarted = saved.rollbackStarted
      if (rollbackStarted) mockRetirementKill(f)
    } else {
      f = await preparedFixture()
      mark("prepared")
      tx = await transactionFixture(f)
      mark("transaction")
      tx.module.beginDockerManAuthorityHandoff(f.lifecycle.plan(), tx.options)
    }
    let lifecycle = f.lifecycle
    for (const name of allRecoverySteps.slice(startIndex)) {
      if (!saved && !recoverySnapshots.has(name) && name !== allRecoverySteps[0]) {
        recoverySnapshots.set(name, { dir: snapshotDirectory(f.rootOptions.prefix), state: f.getState(), rollbackStarted })
      }
      if (name === "configure-resident") f.createTarget()
      if (name === "rollback:freeze-resident") {
        await tx.module.beginDockerManAuthorityRollback(async () => null, tx.options)
        rollbackStarted = true
        mockRetirementKill(f)
      }
      if (name === "rollback:restore-resident") f.createRollback()
      const effect = lifecycle.effect(name)
      mark(name)
      if (name !== interrupted) { await tx.module.runDockerManAuthorityEffect(name, effect, tx.options); continue }
      const apply = vi.fn(async () => { await effect.apply(); throw new Error("crash after concrete effect") })
      // Initial preparation already materialized the first five effects.
      if (await effect.readback() === effect.afterDigest) {
        await tx.module.runDockerManAuthorityEffect(name, effect, tx.options)
        expect(apply).not.toHaveBeenCalled()
      } else {
        await expect(tx.module.runDockerManAuthorityEffect(name, { ...effect, apply }, tx.options)).rejects.toThrow("crash after concrete effect")
        expect(JSON.parse(fs.readFileSync(tx.journalPath, "utf8")).authority.pending.step).toBe(name.replace("rollback:", ""))
        lifecycle = new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)
        await tx.module.runDockerManAuthorityEffect(name, { ...lifecycle.effect(name), apply }, tx.options)
        expect(apply).toHaveBeenCalledOnce()
      }
    }
    expect(JSON.parse(fs.readFileSync(tx.journalPath, "utf8")).authority.state).toBe("retired")
    expect(fs.existsSync(f.p(`${f.epochRoot}/current-token`))).toBe(false)
    expect(fs.existsSync(f.p(`${rootPath}/activation.json`))).toBe(false)
  }))
  const initialRecoverySteps = installSteps.slice(0, 5)
  const initialRecoverySnapshots = new Map<string, { dir: DirectorySnapshot; state: ReturnType<ReturnType<typeof fixture>["getState"]> }>()
  it.each(initialRecoverySteps)("recovers interruption of initial concrete %s, including partial durable writes", async (interrupted) => {
    const saved = initialRecoverySnapshots.get(interrupted)
    let f: ReturnType<typeof fixture>
    let lifecycle: SanctuaryAuthorityRootLifecycle
    let tx: Awaited<ReturnType<typeof transactionFixture>>
    const startIndex = saved ? initialRecoverySteps.indexOf(interrupted) : 0
    if (saved) {
      f = fixture({ prefix: materializeSnapshot(saved.dir), ...saved.state })
      lifecycle = f.lifecycle
      tx = await transactionOptionsFor(f)
      resignTransactionJournal(tx.journalPath)
    } else {
      f = fixture()
      lifecycle = f.staged()
      tx = await transactionFixture(f)
      tx.module.beginDockerManAuthorityHandoff(lifecycle.plan(), tx.options)
      f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    }
    vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
    for (const name of initialRecoverySteps.slice(startIndex)) {
      if (!saved && !initialRecoverySnapshots.has(name) && name !== initialRecoverySteps[0]) {
        initialRecoverySnapshots.set(name, { dir: snapshotDirectory(f.rootOptions.prefix), state: f.getState() })
      }
      const effect = lifecycle.effect(name)
      if (name !== interrupted) { await tx.module.runDockerManAuthorityEffect(name, effect, tx.options); continue }
      const apply = vi.fn(async () => { await effect.apply(); throw new Error("crash after concrete effect") })
      await expect(tx.module.runDockerManAuthorityEffect(name, { ...effect, apply }, tx.options)).rejects.toThrow("crash after concrete effect")
      const restarted = new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)
      await tx.module.runDockerManAuthorityEffect(name, { ...restarted.effect(name), apply }, tx.options)
      expect(apply).toHaveBeenCalledOnce()
    }
  })
  it.each(installSteps.slice(0, 5))("can retire an installation interrupted before %s without starting any ingress", async (interrupted) => {
    const f = fixture()
    const lifecycle = f.staged()
    f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
    for (const name of installSteps.slice(0, installSteps.indexOf(interrupted))) await lifecycle.effect(name).apply()
    for (const step of rollbackSteps.slice(0, 6)) await lifecycle.effect(`rollback:${step}`).apply()
    expect(host.spawn).not.toHaveBeenCalled()
    expect(host.exec.mock.calls.some((call) => call[1][0] === "start")).toBe(false)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/epoch.json`), "utf8")).state).toBe("retired")
  })
  it("refuses unsafe request, root and immutable image identities", () => {
    const f = fixture()
    for (const transaction of [{ ...f.transaction, targetImageId: "bad" }, { ...f.transaction, rollbackImageId: f.transaction.targetImageId }]) {
      expect(() => new SanctuaryAuthorityRootLifecycle(transaction, f.rootOptions)).toThrow(/image/u)
    }
    expect(() => new SanctuaryAuthorityRootLifecycle(f.transaction, { ...f.rootOptions, expectedUid: process.getuid!() + 1 })).toThrow(/root/u)
    expect(() => new SanctuaryAuthorityRootLifecycle(f.transaction, { ...f.rootOptions, expectedGid: process.getgid!() + 1 })).toThrow(/root/u)
    for (const request of [null, {}, { ...f.request, epochId: "" }, { ...f.request, ownerChatId: "43" }, { ...f.request, botId: 123 }, { ...f.request, nodeDigest: "bad" }]) {
      f.write(`${rootPath}/request.json`, request)
      expect(() => new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)).toThrow(/request/u)
    }
    f.write(`${rootPath}/request.json`, f.request)
    fs.chmodSync(f.p(`${rootPath}/request.json`), 0o644)
    expect(() => new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)).toThrow(/private/u)
  })
  it("rejects changed images, predecessor identity, cursor and migration records on a frozen retry", async () => {
    const f = fixture()
    const original = host.exec.getMockImplementation()!
    alterDocker((args, value) => args[0] === "inspect" ? value.replace(digest("old-image"), digest("unknown-image")) : value)
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/image/u)
    host.exec.mockImplementation(original)
    alterDocker((args, value) => vaultOp(args) === "snapshot" ? value.replace('"42"', '"43"') : value)
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/identity/u)
    host.exec.mockImplementation(original)
    await f.lifecycle.effect("freeze-resident").apply()
    const file = `${rootPath}/epochs/fixture-epoch/migration.json`
    const migration = JSON.parse(fs.readFileSync(f.p(file), "utf8"))
    f.write(file, { ...migration, predecessorCursor: -1 })
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/cursor/u)
    f.write(file, { ...migration, botId: "999" })
    await expect(f.lifecycle.effect("freeze-resident").readback()).rejects.toThrow(/identity/u)
  })
  it("refuses a resident which fails to stop, and a token removal attempted while running", async () => {
    const f = fixture()
    await expect(f.lifecycle.effect("remove-resident-token").apply()).rejects.toThrow(/stopped/u)
    alterDocker((args, value) => args[0] === "inspect" ? value.replace('"Running":false', '"Running":true') : value)
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/did not stop/u)
  })
  it("requires all handoff prerequisites and validates presence readback", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await expect(lifecycle.effect("verify-token-rotation").apply()).rejects.toThrow(/frozen/u)
    await expect(lifecycle.effect("transfer-cursor").apply()).rejects.toThrow(/ready/u)
    expect(await lifecycle.boot()).toBe(false)
    for (const step of ["verify-install", "configure-resident", "rollback:verify-rollback"]) expect(await lifecycle.effect(step).readback()).toBe(lifecycle.effect(step).beforeDigest)
    await expect(lifecycle.effect("start-resident").apply()).rejects.toThrow(/ready/u)
    await expect(lifecycle.effect("verify-install").apply()).rejects.toThrow(/readback/u)
    alterDocker((args, value) => vaultOp(args) === "presence" ? '{"tokenPresent":"false"}' : value)
    await expect(lifecycle.effect("remove-resident-token").readback()).rejects.toThrow(/presence/u)
  })
  it("keeps the gateway's own output in a capped root-only log instead of discarding it (D-036)", async () => {
    const f = await preparedFixture()
    await f.lifecycle.effect("start-gateway").apply()
    const options = host.spawn.mock.calls.at(-1)![2] as { stdio: [string, number, number] }
    expect(options.stdio[0]).toBe("ignore")
    expect(options.stdio[1]).toBe(options.stdio[2])
    const log = f.p(`${rootPath}/gateway.log`)
    expect(fs.statSync(log).mode & 0o777).toBe(0o600)
    fs.writeFileSync(log, "x".repeat(5 * 1024 * 1024 + 1))
    fs.rmSync(f.p("/proc/45678"), { recursive: true })
    await f.lifecycle.effect("start-gateway").apply()
    expect(fs.statSync(`${log}.1`).size).toBe(5 * 1024 * 1024 + 1)
    expect(fs.statSync(log).size).toBe(0)
  })

  it("accepts the host keeper as the boot owner and refuses two owners (D-045)", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    const keeper = `#!/bin/sh\n${SANCTUARY_KEEPER_BOOT_LINES.supervisor}\n${SANCTUARY_KEEPER_BOOT_LINES.watchdog}\n`
    f.write("/boot/config/go", keeper)
    await lifecycle.effect("stage-authority").apply()
    expect(fs.readFileSync(f.p("/boot/config/go"), "utf8")).toBe(keeper)
    expect(await lifecycle.effect("stage-authority").readback()).toBe(lifecycle.effect("stage-authority").afterDigest)
    f.write("/boot/config/go", `${keeper}/bin/sh /boot/config/custom/ouro-authority/start.sh --boot & # ouro-authority\n`)
    await expect(lifecycle.effect("stage-authority").readback()).rejects.toThrow(/boot/u)
  })

  it("names the keeper boot lines exactly as the upgrade orchestrator writes them", () => {
    const source = fs.readFileSync("deploy/unraid/sanctuary-butler-upgrade.mjs", "utf8")
    const custom = source.match(/const AUTHORITY_CUSTOM = "([^"]+)"/u)![1]
    const supervisor = `${custom}/gateway-supervisor.sh`
    const watchdog = `${custom}/gateway-keeper-watchdog.sh`
    const cron = source.match(/const WATCHDOG_CRON = `([^`]+)`/u)![1].replace("${GATEWAY_WATCHDOG}", watchdog)
    const written = [...source.matchAll(/g \+= `([^`]+)\\n`/gu)].map((match) => match[1]!.replace("${GATEWAY_SUPERVISOR}", supervisor).replace("${WATCHDOG_CRON}", cron))
    expect(written).toEqual([SANCTUARY_KEEPER_BOOT_LINES.supervisor, SANCTUARY_KEEPER_BOOT_LINES.watchdog])
  })

  it("rejects changed boot ownership, host primitive pins, and conflicting installed bytes", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    f.write("/usr/bin/prlimit", "changed")
    await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow(/primitive/u)
    f.write("/usr/bin/prlimit", "prlimit")
    f.write("/boot/config/go", "#!/bin/sh\n# unknown ouro-authority hook\n")
    await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow(/ambiguous/u)
    f.write("/boot/config/go", "#!/bin/sh")
    await lifecycle.effect("stage-authority").apply()
    f.write("/boot/config/go", "#!/bin/sh\n")
    await expect(lifecycle.effect("stage-authority").readback()).rejects.toThrow(/boot/u)
    f.write(`${rootPath}/package/deploy/unraid/sanctuary-authority-service.sh`, "conflict")
    await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow(/conflicts/u)
  })
  it("adds missing cgroup controllers without replacing enabled unrelated controllers", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    f.write("/sys/fs/cgroup/cgroup.subtree_control", "io")
    await lifecycle.effect("stage-authority").apply()
    expect(fs.readFileSync(f.p("/sys/fs/cgroup/cgroup.subtree_control"), "utf8")).toBe("+cpu +memory +pids")
  })
  it("rejects unsafe temporary files and parents without deleting another owner's file", async () => {
    const f = fixture()
    const token = `${rootPath}/epochs/fixture-epoch/previous-token`
    f.write(`${token}.tmp`, "unrelated")
    fs.chmodSync(f.p(`${token}.tmp`), 0o644)
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/temporary/u)
    expect(fs.readFileSync(f.p(`${token}.tmp`), "utf8")).toBe("unrelated")
    fs.chmodSync(path.dirname(f.p(token)), 0o755)
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/parent/u)
  })
  it("removes only its own secret temporary after failed publication and retries the fenced handoff", async () => {
    const f = fixture()
    const rename = fs.renameSync
    const fault = vi.spyOn(fs, "renameSync").mockImplementation((from, to) => {
      if (String(to).endsWith("/previous-token")) throw new Error("publication interrupted")
      return rename(from, to)
    })
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow("publication interrupted")
    expect(fs.existsSync(f.p(`${rootPath}/epochs/fixture-epoch/previous-token.tmp`))).toBe(false)
    fault.mockRestore()
    await f.lifecycle.effect("freeze-resident").apply()
    expect(await f.lifecycle.effect("freeze-resident").readback()).toBe(f.lifecycle.effect("freeze-resident").afterDigest)
  })
    it.each(["missing", "invalid", "dead", "foreign", "readiness", "signed"])("refuses %s gateway readiness without starting the resident", async (kind) => {
      const f = await preparedFixture()
      const effect = f.lifecycle.effect("start-gateway")
      expect(await effect.readback()).toBe(effect.beforeDigest)
      f.publish()
      if (kind === "missing") fs.unlinkSync(f.p(`${f.epochRoot}/authority.lock`))
      if (kind === "invalid") f.write(`${f.epochRoot}/authority.lock`, "invalid")
      if (kind === "dead") fs.rmSync(f.p("/proc/45678"), { recursive: true })
      if (kind === "foreign") f.write("/proc/45678/cmdline", "unrelated")
      if (kind === "readiness") f.write(`${f.epochRoot}/readiness.json`, { status: "ready", botId: "999" })
      if (kind === "signed") host.cursor.mockResolvedValue({ keyId: "substituted" })
      await expect(effect.readback()).rejects.toThrow(/process|readiness|lock/u)
      expect(host.exec.mock.calls.some((call) => call[1][0] === "start")).toBe(false)
    })
    it("surfaces spawn failure and bounded absent-gateway timeout without resident startup", async () => {
      const f = await preparedFixture()
      vi.useFakeTimers()
      host.spawn.mockImplementation(() => ({ unref: vi.fn(), once: (event: string, listener: () => void) => { if (event === "error") listener() } }))
      const launch = expect(f.lifecycle.effect("start-gateway").apply()).rejects.toThrow(/failed to launch/u)
      await vi.advanceTimersByTimeAsync(60_000)
      await launch
      host.spawn.mockImplementation(() => ({ unref: vi.fn(), once: vi.fn() }))
      const pendingStart = Date.now()
      const pending = f.lifecycle.effect("start-gateway").apply()
      const failure = expect(pending).rejects.toThrow(/timed out/u)
      // Readiness has a 15-minute budget: a cold Unraid page cache makes the gateway's
      // package verification take minutes.
      await vi.advanceTimersByTimeAsync(100)
      vi.setSystemTime(pendingStart + 899_800)
      await vi.advanceTimersByTimeAsync(100)
      await vi.advanceTimersByTimeAsync(100)
      await failure
      expect(host.exec.mock.calls.some((call) => call[1][0] === "start")).toBe(false)
    })
    describe("a gateway that exits before readiness", () => {
      const exiting = (f: Awaited<ReturnType<typeof preparedFixture>>, outcomes: Array<"ready" | "exit" | "signal">, log = "") => {
        host.spawn.mockImplementation(() => {
          const outcome = outcomes.shift() ?? "exit"
          if (log) fs.appendFileSync(f.p(`${rootPath}/gateway.log`), log)
          const listeners: Record<string, (...args: unknown[]) => void> = {}
          if (outcome === "ready") f.publish()
          else setTimeout(() => listeners.exit?.(outcome === "signal" ? null : 1, outcome === "signal" ? "SIGKILL" : null), 3_000)
          return { unref: vi.fn(), once: (event: string, listener: (...args: unknown[]) => void) => { listeners[event] = listener } }
        })
      }
      it("relaunches with backoff and succeeds once a later attempt becomes ready", async () => {
        const f = await preparedFixture()
        vi.useFakeTimers()
        exiting(f, ["exit", "signal", "ready"])
        const apply = f.lifecycle.effect("start-gateway").apply()
        await vi.advanceTimersByTimeAsync(3_000 + 2_000 + 3_000 + 10_000 + 1_000)
        await apply
        expect(host.spawn).toHaveBeenCalledTimes(3)
      })
      it("fails promptly after the last attempt, naming the exit and quoting the masked gateway.log tail", async () => {
        const f = await preparedFixture()
        vi.useFakeTimers()
        exiting(f, [], `${"x".repeat(3_000)}\nfetch failed for 123456:abcdefghijklmnopqrstuvwxyz0123\n`)
        const apply = f.lifecycle.effect("start-gateway").apply()
        const failure = expect(apply).rejects.toThrow(/exited \(code 1\) before readiness after 4 attempts; gateway\.log tail:\n[^]*fetch failed for \[token\]$/u)
        // 4 launches x 3 s to exit, plus 2 + 10 + 30 s of backoff: far below the 900 s readiness budget.
        await vi.advanceTimersByTimeAsync(12_000 + 42_000 + 1_000)
        await failure
        expect(host.spawn).toHaveBeenCalledTimes(4)
        expect(host.exec.mock.calls.some((call) => call[1][0] === "start")).toBe(false)
      })
      it("never extends the readiness budget: a gateway dying at 14:59 is not relaunched with a fresh 900 s", async () => {
        const f = await preparedFixture()
        vi.useFakeTimers()
        let onExit: ((code: number | null, signal: string | null) => void) | undefined
        host.spawn.mockImplementation(() => ({ unref: vi.fn(), once: (event: string, listener: (...args: unknown[]) => void) => { if (event === "exit") onExit = listener as (code: number | null, signal: string | null) => void } }))
        const start = Date.now()
        const apply = f.lifecycle.effect("start-gateway").apply()
        const failure = expect(apply).rejects.toThrow(/exited \(code 1\) before readiness after 1 attempts/u)
        await vi.advanceTimersByTimeAsync(100)
        vi.setSystemTime(start + 899_000)
        onExit!(1, null)
        await vi.advanceTimersByTimeAsync(100)
        await failure
        expect(host.spawn).toHaveBeenCalledOnce()
      })
      it("gives each relaunch only the budget that remains", async () => {
        const f = await preparedFixture()
        vi.useFakeTimers()
        let launches = 0
        let onFirstExit: ((code: number | null, signal: string | null) => void) | undefined
        host.spawn.mockImplementation(() => {
          launches += 1
          return { unref: vi.fn(), once: (event: string, listener: (...args: unknown[]) => void) => { if (event === "exit" && launches === 1) onFirstExit = listener as (code: number | null, signal: string | null) => void } }
        })
        const start = Date.now()
        const apply = f.lifecycle.effect("start-gateway").apply()
        const failure = expect(apply).rejects.toThrow(/timed out/u)
        // The second launch never exits or becomes ready; it must time out at the original deadline (900 s), not 800 s + 2 s + 900 s.
        await vi.advanceTimersByTimeAsync(100)
        vi.setSystemTime(start + 800_000)
        onFirstExit!(1, null)
        await vi.advanceTimersByTimeAsync(2_100)
        vi.setSystemTime(start + 899_800)
        await vi.advanceTimersByTimeAsync(100)
        await vi.advanceTimersByTimeAsync(100)
        await failure
        expect(host.spawn).toHaveBeenCalledTimes(2)
      })
      it("masks a token before trimming the log tail, so a token cut at the boundary leaves no fragment", async () => {
        const f = await preparedFixture()
        vi.useFakeTimers()
        const token = "123456789:ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef"
        // Unmasked, the last 2000 characters would begin with the final 12 characters of the token.
        exiting(f, [], `${"x".repeat(500)} ${token}\n${"y".repeat(1_987)}`)
        const apply = f.lifecycle.effect("start-gateway").apply()
        const message = apply.then(() => "", (error: Error) => error.message)
        await vi.advanceTimersByTimeAsync(60_000)
        const text = await message
        expect(text).toContain("gateway.log tail")
        expect(text).not.toContain(token.slice(-12))
        expect(text).toMatch(/y{1900}/u)
      })
      it("reports a signal exit and an empty gateway.log honestly", async () => {
        const f = await preparedFixture()
        vi.useFakeTimers()
        exiting(f, ["signal", "signal", "signal", "signal"])
        const apply = f.lifecycle.effect("start-gateway").apply()
        const failure = expect(apply).rejects.toThrow(/exited \(SIGKILL\)[^]*\(gateway\.log is empty\)/u)
        await vi.advanceTimersByTimeAsync(60_000)
        await failure
      })
      it("reports a missing gateway.log", async () => {
        const f = await preparedFixture()
        vi.useFakeTimers()
        host.spawn.mockImplementation(() => ({ unref: vi.fn(), once: (event: string, listener: (...args: unknown[]) => void) => { if (event === "exit") setTimeout(() => { fs.rmSync(f.p(`${rootPath}/gateway.log`), { force: true }); listener(1, null) }, 10) } }))
        const apply = f.lifecycle.effect("start-gateway").apply()
        // The last attempt's log is removed just before its exit is reported, so the tail finds none.
        const failure = expect(apply).rejects.toThrow(/\(no gateway\.log\)/u)
        await vi.advanceTimersByTimeAsync(60_000)
        await failure
      })
    })
    it("adopts one already-live gateway and refuses changed token custody before starting another", async () => {
      const f = await preparedFixture()
      f.publish()
      await f.lifecycle.effect("start-gateway").apply()
      expect(host.spawn).not.toHaveBeenCalled()
      alterDocker((args, value) => vaultOp(args) === "presence" ? '{"tokenPresent":true}' : value)
      await expect(f.lifecycle.effect("start-gateway").apply()).rejects.toThrow(/custody/u)
    })
    it("validates epoch and exact transferred cursor rather than trusting files", async () => {
      const f = await preparedFixture()
      const migrationFile = `${f.epochRoot}/migration.json`
      const migration = JSON.parse(fs.readFileSync(f.p(migrationFile), "utf8"))
      f.write(migrationFile, { ...migration, predecessorCursor: 88 })
      await expect(f.lifecycle.effect("verify-token-rotation").readback()).rejects.toThrow(/epoch identity/u)
      f.write(migrationFile, migration)
      const { FileSanctuaryTelegramAuthorityGateway } = await import("../../../heart/daemon/sanctuary-telegram-authority-gateway")
      vi.spyOn(FileSanctuaryTelegramAuthorityGateway.prototype, "cursor").mockReturnValue(88)
      await expect(f.lifecycle.effect("transfer-cursor").readback()).rejects.toThrow(/cursor/u)
    })
    it.each(["autostart", "autostart-mode", "mount", "token", "rollback", "unhealthy"])("blocks installation activation for %s", async (kind) => {
      const f = await preparedFixture()
      f.publish()
      f.createTarget()
      if (kind === "autostart") f.write("/var/lib/docker/unraid-autostart", "ouro-butler 0\njellyfin 0\n")
      if (kind === "autostart-mode") fs.chmodSync(f.p("/var/lib/docker/unraid-autostart"), 0o666)
      if (kind === "mount") alterDocker((args, value) => args[0] === "inspect" ? value.replace('"RW":false', '"RW":true') : value)
      if (kind === "token") alterDocker((args, value) => args[0] === "inspect" ? value.replace('"Env":[]', '"Env":["TELEGRAM_BOT_TOKEN=forbidden"]') : value)
      if (["autostart", "autostart-mode", "mount", "token"].includes(kind)) {
        await expect(f.lifecycle.effect("configure-resident").apply()).rejects.toThrow()
        return
      }
      await f.lifecycle.effect("configure-resident").apply()
      if (kind === "rollback") alterDocker((args, value) => {
        if (args[0] === "inspect") { const list = JSON.parse(value); list.push({ ...list[0], Name: "/ouro-butler-rollback", State: { Running: true } }); return JSON.stringify(list) }
        return value
      })
      if (kind === "unhealthy") {
        f.setRunning(true)
        alterDocker((args, value) => args[0] === "inspect" ? value.replace('"healthy"', '"unhealthy"') : value)
        await expect(f.lifecycle.effect("verify-install").apply()).rejects.toThrow(/readback/u)
      } else await expect(f.lifecycle.effect("start-resident").apply()).rejects.toThrow(/rollback/u)
    })
    it("refuses boot during a pending transaction and a rollback epoch without touching Docker", async () => {
      const f = await preparedFixture()
      f.write(`${rootPath}/activation.json`, { ...f.transaction, state: "active", epochId: f.request.epochId })
      f.write("/boot/config/custom/ouro-butler/docker-man-template-transaction.json", "{}")
      await expect(f.lifecycle.boot()).rejects.toThrow(/recovery/u)
      fs.unlinkSync(f.p("/boot/config/custom/ouro-butler/docker-man-template-transaction.json"))
      f.createTarget()
      alterDocker((args, value) => {
        if (args[0] === "inspect") { const list = JSON.parse(value); list.push({ ...list[0], Name: "/ouro-butler-rollback", State: { Running: true } }); return JSON.stringify(list) }
        return value
      })
      await expect(f.lifecycle.boot()).rejects.toThrow(/rollback/u)
    })
    it("retires a live gateway, waits for exact cleanup, and stops only its bound PID", async () => {
      const f = await preparedFixture()
      f.publish()
      const kill = vi.spyOn(process, "kill").mockImplementation((pid, signal) => {
        expect(pid).toBe(45678)
        if (signal === "SIGUSR2") f.write(`${f.epochRoot}/retirement.json`, { schemaVersion: 1, keyId: f.epoch.epochId, publicKeyDigest: f.epoch.publicKeyDigest, quiescent: true, cursor: 91 })
        if (signal === "SIGTERM") fs.rmSync(f.p("/proc/45678"), { recursive: true })
        return true
      })
      await expect(f.lifecycle.effect("rollback:stop-gateway").apply()).rejects.toThrow(/retire/u)
      await f.lifecycle.effect("rollback:retire-registrations").apply()
      await expect(f.lifecycle.effect("rollback:end-epoch").apply()).rejects.toThrow(/stop/u)
      await f.lifecycle.effect("rollback:stop-gateway").apply()
      await f.lifecycle.effect("rollback:end-epoch").apply()
      expect(kill.mock.calls).toEqual([[45678, "SIGUSR2"], [45678, "SIGTERM"]])
      await expect(f.lifecycle.effect("verify-token-rotation").readback()).rejects.toThrow(/retired/u)
    })
    it.each(["before-open", "after-open", "before-realpath"])("treats a lock the exiting gateway unlinks mid-read (%s) as stopped, but keeps refusing an unsafe lock", async (moment) => {
      const f = await preparedFixture()
      f.publish()
      f.write(`${f.epochRoot}/retirement.json`, { schemaVersion: 1, keyId: f.epoch.epochId, publicKeyDigest: f.epoch.publicKeyDigest, quiescent: true, cursor: 91 })
      const lock = f.p(`${f.epochRoot}/authority.lock`)
      let exiting = false
      const exit = () => { exiting = false; fs.unlinkSync(lock); fs.rmSync(f.p("/proc/45678"), { recursive: true }) }
      const open = fs.openSync, realpath = fs.realpathSync
      // The gateway deletes its lock between #pid's existence check and the end of its private read, as on Sanctuary on 2026-10-25 (ENOENT from lstat).
      vi.spyOn(fs, "openSync").mockImplementation(((file, flags, mode) => {
        if (!exiting || file !== lock || moment === "before-realpath") return open(file, flags, mode)
        if (moment === "before-open") { exit(); return open(file, flags, mode) }
        const fd = open(file, flags, mode)
        exit()
        return fd
      }) as typeof fs.openSync)
      vi.spyOn(fs, "realpathSync").mockImplementation(((file, options) => {
        if (exiting && file === lock && moment === "before-realpath") exit()
        return realpath(file, options)
      }) as typeof fs.realpathSync)
      const kill = vi.spyOn(process, "kill").mockImplementation((_pid, signal) => { if (signal === "SIGTERM") exiting = true; return true })
      await f.lifecycle.effect("rollback:stop-gateway").apply()
      expect(kill.mock.calls).toEqual([[45678, "SIGTERM"]])
      expect(fs.existsSync(f.p(`${f.epochRoot}/readiness.json`))).toBe(false)
      f.publish()
      fs.chmodSync(lock, 0o644)
      await expect(f.lifecycle.effect("rollback:stop-gateway").apply()).rejects.toThrow(/private file is unsafe/u)
    })
    it("refuses incomplete or changed retirement and offline reconciliation failure", async () => {
      const f = await preparedFixture()
      await expect(f.lifecycle.effect("rollback:end-epoch").apply()).rejects.toThrow(/retire/u)
      f.write(`${f.epochRoot}/retirement.json`, { schemaVersion: 1, keyId: f.epoch.epochId, publicKeyDigest: f.epoch.publicKeyDigest, quiescent: true, cursor: 91 })
      fs.mkdirSync(f.p("/sys/fs/cgroup/ouro-authority/live-attempt"), { mode: 0o700 })
      await expect(f.lifecycle.effect("rollback:retire-registrations").readback()).rejects.toThrow(/cleanup/u)
      fs.rmdirSync(f.p("/sys/fs/cgroup/ouro-authority/live-attempt"))
      fs.unlinkSync(f.p(`${f.epochRoot}/retirement.json`))
      const original = host.exec.getMockImplementation()!
      host.exec.mockImplementation((file, args, options) => args.includes("--retire-only") ? "" : original(file, args, options))
      await expect(f.lifecycle.effect("rollback:retire-registrations").apply()).rejects.toThrow(/readback/u)
    })
    it("recovers an interrupted token handoff after root-token unlink and rejects changed custody", async () => {
      const f = await preparedFixture()
      for (const step of rollbackSteps.slice(0, 5)) await f.lifecycle.effect(`rollback:${step}`).apply()
      const restored = f.lifecycle.effect("rollback:restore-token-cursor")
      await restored.apply()
      await restored.apply()
      fs.unlinkSync(f.p(`${f.epochRoot}/restored.json`))
      await restored.apply()
      expect(await restored.readback()).toBe(restored.afterDigest)
      f.write(`${rootPath}/incoming-token`, "123:differentTokenabcdefghijklmnopqrstuvwxyz")
      await expect(restored.apply()).rejects.toThrow(/incoming token/u)
      fs.unlinkSync(f.p(`${rootPath}/incoming-token`))
      f.createTarget()
      await expect(f.lifecycle.effect("rollback:verify-rollback").apply()).rejects.toThrow(/rollback/u)
      f.createRollback()
      await f.lifecycle.effect("rollback:restore-resident").apply()
      await f.lifecycle.effect("rollback:restore-resident").apply()
      await f.lifecycle.effect("rollback:verify-rollback").apply()
      expect(await f.lifecycle.effect("rollback:verify-rollback").readback()).toBe(f.lifecycle.effect("rollback:verify-rollback").afterDigest)
    })
  it.each(["stage.json", "configured.json", "activation.json"])("rejects changed %s metadata instead of trusting a marker's existence", async (marker) => {
    const f = await preparedFixture()
    await f.lifecycle.effect("start-gateway").apply()
    f.createTarget()
    for (const step of ["configure-resident", "start-resident", "verify-install"]) await f.lifecycle.effect(step).apply()
    const file = marker === "activation.json" ? `${rootPath}/${marker}` : `${f.epochRoot}/${marker}`
    f.write(file, { ...JSON.parse(fs.readFileSync(f.p(file), "utf8")), targetImageId: digest("substitution") })
    const step = marker === "stage.json" ? "stage-authority" : marker === "configured.json" ? "configure-resident" : "verify-install"
    await expect(f.lifecycle.effect(step).readback()).rejects.toThrow(/identity|record/u)
  })
  it("rejects mode drift in installed package files instead of chmod-repairing them", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    await lifecycle.effect("stage-authority").apply()
    const file = f.p(`${rootPath}/package/deploy/unraid/sanctuary-authority-service.sh`)
    fs.chmodSync(file, 0o777)
    await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow(/unsafe/u)
    expect(fs.statSync(file).mode & 0o777).toBe(0o777)
  })
  it("refuses a hash-correct package missing the lifecycle executable", async () => {
    const f = fixture()
    f.staged()
    const name = "dist/heart/daemon/sanctuary-authority-root-lifecycle.js"
    const manifest = JSON.parse(fs.readFileSync(f.p(`${rootPath}/package-manifest.json`), "utf8"))
    delete manifest.files[name]
    fs.unlinkSync(f.p(`${rootPath}/incoming-package/${name}`))
    f.request.packageDigest = digest(JSON.stringify(manifest))
    f.write(`${rootPath}/package-manifest.json`, manifest)
    f.write(`${rootPath}/request.json`, f.request)
    const lifecycle = new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)
    await lifecycle.effect("freeze-resident").apply()
    await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow(/program/u)
  })
  it("starts only the gateway on two cold boots with delayed readiness, leaving tokenless Docker recovery and autostart untouched", async () => {
    const f = await preparedFixture()
    await f.lifecycle.effect("start-gateway").apply()
    f.createTarget()
    for (const step of ["configure-resident", "start-resident", "verify-install"]) await f.lifecycle.effect(step).apply()
    f.write("/var/lib/docker/unraid-autostart", "jellyfin 0\nouro-butler 0\nunrelated 5\n")
    vi.useFakeTimers()
    for (let cycle = 0; cycle < 2; cycle++) {
      fs.rmSync(f.p("/proc/45678"), { recursive: true })
      // Persistent readiness is stale after a cold boot; /run is empty.
      host.spawn.mockImplementation(() => { setTimeout(f.publish, 300); return { unref: vi.fn(), once: vi.fn() } })
      host.exec.mockClear()
      host.cursor.mockClear()
      const boot = f.lifecycle.boot()
      await vi.advanceTimersByTimeAsync(200)
      expect(host.cursor).not.toHaveBeenCalled()
      expect(host.exec.mock.calls.some((call) => ["start", "stop", "update"].includes(call[1][0]))).toBe(false)
      await vi.advanceTimersByTimeAsync(200)
      await expect(boot).resolves.toBe(true)
      expect(host.exec.mock.calls.some((call) => ["start", "stop", "update"].includes(call[1][0]))).toBe(false)
      expect(fs.readFileSync(f.p("/var/lib/docker/unraid-autostart"), "utf8")).toBe("jellyfin 0\nouro-butler 0\nunrelated 5\n")
    }
  })
  it("requires a fresh issuer/token epoch after rollback and preserves the retired epoch history", async () => {
    const f = await preparedFixture()
    for (const step of ["freeze-resident", "retire-registrations", "reconcile-executions", "stop-gateway", "end-epoch", "restore-token-cursor"]) await f.lifecycle.effect(`rollback:${step}`).apply()
    const previousEpoch = fs.readFileSync(f.p(`${f.epochRoot}/epoch.json`), "utf8")
    const previousKey = fs.readFileSync(f.p(`${f.epochRoot}/issuer.pem`), "utf8")
    f.request.epochId = "second-epoch"
    f.write(`${rootPath}/request.json`, f.request)
    f.write(`${rootPath}/incoming-token`, "123:thirdTokenabcdefghijklmnopqrstuvwxyz")
    vi.mocked(fetch).mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("newToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("newToken") ? 401 : 200 }))
    const lifecycle = new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)
    for (const step of ["freeze-resident", "stage-authority", "verify-token-rotation", "transfer-cursor", "remove-resident-token"]) {
      const effect = lifecycle.effect(step)
      expect(await effect.readback()).toBe(effect.beforeDigest)
      await effect.apply()
      expect(await effect.readback()).toBe(effect.afterDigest)
    }
    const epoch = JSON.parse(fs.readFileSync(f.p(`${rootPath}/epochs/second-epoch/epoch.json`), "utf8"))
    expect(epoch).toMatchObject({ state: "prepared", predecessorCursor: 91 })
    expect(epoch.publicKeyDigest).not.toBe(f.epoch.publicKeyDigest)
    expect(epoch.tokenDigest).not.toBe(f.epoch.tokenDigest)
    expect(fs.readFileSync(f.p(`${f.epochRoot}/epoch.json`), "utf8")).toBe(previousEpoch)
    expect(fs.readFileSync(f.p(`${f.epochRoot}/issuer.pem`), "utf8")).toBe(previousKey)
  })
  it("refuses mutable root ownership instead of repairing it", () => {
    const f = fixture()
    fs.chmodSync(f.p(rootPath), 0o770)
    expect(() => new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)).toThrow(/directory/u)
    expect(fs.statSync(f.p(rootPath)).mode & 0o777).toBe(0o770)
  })
  it("binds its plan to root-only same-bot coordinates and the reviewed package", () => {
    const f = fixture()
    expect(f.lifecycle.plan()).toEqual({
      schemaVersion: 1, epochId: "fixture-epoch", botId: "123", ownerUserId: "42", ownerChatId: "42",
      packageDigest: digest("manifest"), publicKeyDigest: null, predecessorContract: "canonical-pre-gateway", targetContract: "canonical-gateway",
    })
  })
  it("stops the exact resident before the private vault snapshot and transfers the exact offset without touching history", async () => {
    const f = fixture()
    f.write(`${bundle}/policy.json`, "preserved")
    f.write(`${bundle}/state/history.json`, "preserved-history")
    const effect = f.lifecycle.effect("freeze-resident")
    expect(await effect.readback()).toBe(effect.beforeDigest)
    await effect.apply()
    expect(await effect.readback()).toBe(effect.afterDigest)
    const calls = host.exec.mock.calls.map((call) => call[1][0])
    expect(calls.indexOf("stop")).toBeLessThan(calls.indexOf("run"))
    const vaultArgs = host.exec.mock.calls.find((call) => call[1][0] === "run")![1] as string[]
    expect(vaultArgs).toContain(`type=bind,src=${bundle},dst=/home/ouro/AgentBundles/sanctuary.ouro,readonly`)
    expect(vaultArgs).toContain("/home/ouro/.ouro-cli/bitwarden:rw,nosuid,nodev,noexec,mode=0700")
    // D-018: a bare cap-dropped root cannot read the resident-owned credential
    // files. The fenced read restores exactly CAP_DAC_OVERRIDE and copies the
    // read-only bitwarden data into a writable tmpfs before running the CLI.
    expect(vaultArgs).toContain("--cap-drop=ALL")
    expect(vaultArgs).toContain("--cap-add=DAC_OVERRIDE")
    expect(vaultArgs).toContain(`type=bind,src=${runtime}/bitwarden,dst=/home/ouro/.bw-src,readonly`)
    expect(vaultArgs.at(-1)).toMatch(/^cp -r \/home\/ouro\/\.bw-src\/\. \/home\/ouro\/\.ouro-cli\/bitwarden\/ && exec \/usr\/local\/bin\/node \S+ vault snapshot$/u)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/migration.json`), "utf8"))).toMatchObject({ predecessorCursor: 87, botId: "123" })
    expect(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/previous-token`), "utf8")).toBe(oldToken)
    expect(fs.readFileSync(f.p(`${bundle}/policy.json`), "utf8")).toBe("preserved")
    expect(fs.readFileSync(f.p(`${bundle}/state/history.json`), "utf8")).toBe("preserved-history")
    expect(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/migration.json`), "utf8")).not.toContain(oldToken)
    host.exec.mockClear()
    expect(await effect.readback()).toBe(effect.afterDigest)
    expect(host.exec.mock.calls.some((call) => call[1][0] === "run")).toBe(false)
  })
  it("persists vault writes: remove-resident-token binds the real store writable, never a throwaway copy (D-021)", async () => {
    await preparedFixture(true)
    // snapshot/presence are reads (copied into a tmpfs); remove is a write whose
    // whole point is to change the vault, so it must bind the real store writable.
    // Copying to tmpfs here silently discards the removal and fails the readback.
    const runArgs = host.exec.mock.calls.find((call) => call[1][0] === "run" && String((call[1] as string[]).at(-1)).endsWith("vault remove"))![1] as string[]
    expect(runArgs).toContain(`type=bind,src=${runtime}/bitwarden,dst=/home/ouro/.ouro-cli/bitwarden`)
    expect(runArgs).not.toContain(`type=bind,src=${runtime}/bitwarden,dst=/home/ouro/.bw-src,readonly`)
    expect(runArgs).not.toContain("/home/ouro/.ouro-cli/bitwarden:rw,nosuid,nodev,noexec,mode=0700")
    expect(runArgs).toContain("--cap-add=DAC_OVERRIDE")
    expect(String(runArgs.at(-1))).toMatch(/^exec \/usr\/local\/bin\/node \S+ vault remove$/u)
  })
  it("refuses an unrelated direct poller sharing the resident bundle without stopping it", async () => {
    const f = fixture()
    host.exec.mockImplementation((_file, args) => args[0] === "ps" ? '{"Names":"rogue"}\n' : JSON.stringify([{ Name: "/rogue", State: { Running: true }, Mounts: [{ Source: bundle }] }]))
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/poller/u)
    expect(host.exec.mock.calls.some((call) => call[1][0] === "stop")).toBe(false)
  })
  it("refuses a container that mounts the host bundle under the Butler's other name", async () => {
    const f = fixture()
    host.exec.mockImplementation((_file, args) => args[0] === "ps" ? '{"Names":"rogue"}\n' : JSON.stringify([{ Name: "/rogue", State: { Running: true }, Mounts: [{ Source: "/mnt/user/appdata/ouro-butler/agent/butler.ouro" }] }]))
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/poller/u)
  })
  it("skips a container that exits between the listing and its inspect, as the 1435 upgrade met", async () => {
    const f = fixture()
    const listed = '{"Names":"ouro-eval-1daaed8f-household"}\n'
    let listings = 0
    host.exec.mockImplementation((_file, args) => {
      if (args[0] === "ps") return listings++ === 0 ? listed : ""
      if (args[0] === "inspect") throw new Error("Command failed: /usr/bin/docker inspect ouro-eval-1daaed8f-household")
      return ""
    })
    const failure = await f.lifecycle.effect("freeze-resident").apply().then(() => null, (error: unknown) => String(error))
    expect(failure ?? "").not.toMatch(/inspect ouro-eval/u)
    expect(host.exec.mock.calls.some((call) => call[1][0] === "inspect" && call[1][1] === "ouro-eval-1daaed8f-household")).toBe(true)
  })
  it.each(["rollback:freeze-resident", "rollback:restore-token-cursor"])("skips a vanished container on the rollback's %s too, as the 1435 rollback met (#1761)", async (step) => {
    const f = fixture()
    host.exec.mockImplementation((_file, args) => {
      if (args[0] === "ps") return args.includes("-a") ? "" : '{"Names":"objective_volhard"}\n'
      if (args[0] === "inspect") throw new Error("Error: No such object: objective_volhard")
      return ""
    })
    let listings = 0
    const base = host.exec.getMockImplementation()!
    host.exec.mockImplementation((file, args, ...rest) => (args[0] === "ps" && !args.includes("-a") && listings++ > 0 ? "" : base(file, args, ...rest)))
    const failure = await f.lifecycle.effect(step).apply().then(() => null, (error: unknown) => String(error))
    expect(failure ?? "").not.toMatch(/objective_volhard/u)
    expect(host.exec.mock.calls.some((call) => call[1][0] === "inspect" && call[1][1] === "objective_volhard")).toBe(true)
  })
  it("still fails when a container that is still running can't be inspected", async () => {
    const f = fixture()
    host.exec.mockImplementation((_file, args) => {
      if (args[0] === "ps") return '{"Names":"stuck"}\n'
      if (args[0] === "inspect") throw new Error("Command failed: /usr/bin/docker inspect stuck")
      return ""
    })
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/inspect stuck/u)
  })
  it("refuses unsafe requests, changed bot identity, corrupt cursor and unknown effects", async () => {
    const f = fixture()
    expect(() => f.lifecycle.effect("arbitrary-root-command")).toThrow(/effect/u)
    f.write(`${bundle}/state/senses/telegram/offset.json`, { nextUpdateId: -1 })
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/offset/u)
    expect(fs.existsSync(f.p(`${rootPath}/epochs/fixture-epoch/migration.json`))).toBe(false)
  })
  it("installs the exact package and persistent boot hook while preserving unrelated boot bytes", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    const effect = lifecycle.effect("stage-authority")
    expect(await effect.readback()).toBe(effect.beforeDigest)
    await effect.apply()
    expect(await effect.readback()).toBe(effect.afterDigest)
    expect(fs.readFileSync(f.p("/boot/config/go"), "utf8")).toContain("# preserve unrelated boot state\n")
    expect(fs.readFileSync(f.p("/boot/config/go"), "utf8")).toContain("/boot/config/custom/ouro-authority/start.sh")
    await effect.apply()
    expect(fs.readFileSync(f.p("/boot/config/go"), "utf8").match(/start.sh/gu)).toHaveLength(1)
    f.write(`${rootPath}/package/dist/heart/daemon/sanctuary-host-supervisor-entry.js`, "tampered")
    await expect(effect.readback()).rejects.toThrow(/metadata|digest/u)
  })
  it("refuses a pre-existing package symlink before chmod can mutate its external target", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    await lifecycle.effect("freeze-resident").apply()
    await lifecycle.effect("stage-authority").apply()
    const name = "deploy/unraid/sanctuary-authority-service.sh"
    f.write("/unrelated-file", name)
    fs.unlinkSync(f.p(`${rootPath}/package/${name}`))
    fs.symlinkSync(f.p("/unrelated-file"), f.p(`${rootPath}/package/${name}`))
    await expect(lifecycle.effect("stage-authority").apply()).rejects.toThrow()
    expect(fs.lstatSync(f.p("/unrelated-file")).mode & 0o777).toBe(0o600)
  })
  it("prepares a fresh same-bot issuer, initializes the exact cursor and writes bound root configuration", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
    await lifecycle.effect("freeze-resident").apply()
    await lifecycle.effect("stage-authority").apply()
    const rotation = lifecycle.effect("verify-token-rotation")
    await rotation.apply()
    expect(await rotation.readback()).toBe(rotation.afterDigest)
    expect(fetch.mock.calls.map((call) => String(call[0]))).toEqual([
      `https://api.telegram.org/bot${oldToken}/getMe`,
      "https://api.telegram.org/bot123:newTokenabcdefghijklmnopqrstuvwxyz/getMe",
    ])
    const transfer = lifecycle.effect("transfer-cursor")
    await transfer.apply()
    expect(await transfer.readback()).toBe(transfer.afterDigest)
    const config = JSON.parse(fs.readFileSync(f.p(`${rootPath}/active.json`), "utf8"))
    expect(config).toMatchObject({ keyId: "fixture-epoch", botId: "123", packageManifestDigest: f.request.packageDigest })
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/epoch.json`), "utf8")).predecessorCursor).toBe(87)
    f.write(`${rootPath}/active.json`, { ...config, hostShellDigest: digest("substituted-shell") })
    await expect(transfer.readback()).rejects.toThrow(/configuration/u)
  })
  it("proves both vault owners empty and starts a pinned gateway before activating the target resident", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
    for (const step of ["freeze-resident", "stage-authority", "verify-token-rotation", "transfer-cursor", "remove-resident-token"]) {
      await lifecycle.effect(step).apply()
      expect(await lifecycle.effect(step).readback()).toBe(lifecycle.effect(step).afterDigest)
    }
    const epochRoot = `${rootPath}/epochs/fixture-epoch`
    const epoch = JSON.parse(fs.readFileSync(f.p(`${epochRoot}/epoch.json`), "utf8"))
    host.cursor.mockResolvedValue({ ...lifecycle.plan(), keyId: "fixture-epoch", publicKeyDigest: epoch.publicKeyDigest, cursor: 87 })
    host.spawn.mockImplementation(() => {
      f.write(`${epochRoot}/authority.lock`, "45678")
      f.write("/proc/45678/status", `Uid:\t${process.getuid!()}\t${process.getuid!()}\t${process.getuid!()}\t${process.getuid!()}\n`)
      f.write("/proc/45678/cmdline", `${f.p("/usr/local/bin/node")}\0${f.p(`${rootPath}/package/dist/heart/daemon/sanctuary-telegram-authority-entry.js`)}\0--config\0${f.p(`${rootPath}/active.json`)}\0`)
      f.write(`${epochRoot}/readiness.json`, { status: "ready", botId: "123", publicKeyDigest: epoch.publicKeyDigest })
      return { unref: vi.fn(), once: vi.fn() }
    })
    await lifecycle.effect("start-gateway").apply()
    expect(await lifecycle.effect("start-gateway").readback()).toBe(lifecycle.effect("start-gateway").afterDigest)
    expect(host.close).toHaveBeenCalledTimes(host.cursor.mock.calls.length)
    await expect(lifecycle.effect("configure-resident").apply()).rejects.toThrow(/target/u)
    f.createTarget()
    await lifecycle.effect("configure-resident").apply()
    await lifecycle.effect("start-resident").apply()
    await lifecycle.effect("verify-install").apply()
    expect(host.exec.mock.calls.some((call) => call[1][0] === "update")).toBe(false)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/activation.json`), "utf8"))).toMatchObject({ state: "active", epochId: "fixture-epoch" })
    expect(host.spawn).toHaveBeenCalledOnce()
    expect(host.exec.mock.calls.find((call) => call[1][0] === "start")![1]).toEqual(["start", "ouro-butler"])
    // Boot uses installed assets, not an operator's disposable extraction stage.
    fs.rmSync(f.p(`${rootPath}/incoming-package`), { recursive: true })
    fs.rmSync(f.p("/proc/45678"), { recursive: true })
    fs.unlinkSync(f.p(`${epochRoot}/authority.lock`))
    fs.unlinkSync(f.p(`${epochRoot}/readiness.json`))
    await lifecycle.boot()
    expect(host.spawn).toHaveBeenCalledTimes(2)
  })
  it("retires and reconciles before current-token/cursor handoff, then starts only the restored three-mount image", async () => {
    const f = fixture()
    const lifecycle = f.staged()
    f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).includes("oldToken") ? { ok: false } : { ok: true, result: { id: 123 } }), { status: String(url).includes("oldToken") ? 401 : 200 }))
    for (const step of ["freeze-resident", "stage-authority", "verify-token-rotation", "transfer-cursor", "remove-resident-token"]) await lifecycle.effect(step).apply()
    await expect(lifecycle.effect("rollback:restore-token-cursor").apply()).rejects.toThrow(/retire/u)
    f.createTarget()
    for (const step of ["freeze-resident", "retire-registrations", "reconcile-executions", "stop-gateway", "end-epoch", "restore-token-cursor"]) {
      const effect = lifecycle.effect(`rollback:${step}`)
      await effect.apply()
      expect(await effect.readback()).toBe(effect.afterDigest)
    }
    const epoch = JSON.parse(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/epoch.json`), "utf8"))
    expect(epoch).toMatchObject({ state: "retired", terminalCursor: 91 })
    expect(JSON.parse(fs.readFileSync(f.p(`${bundle}/state/senses/telegram/offset.json`), "utf8"))).toEqual({ nextUpdateId: 91 })
    await expect(lifecycle.effect("rollback:restore-resident").apply()).rejects.toThrow(/rollback/u)
    f.createRollback()
    await lifecycle.effect("rollback:restore-resident").apply()
    await lifecycle.effect("rollback:verify-rollback").apply()
    const restore = host.exec.mock.calls.findIndex((call) => vaultOp(call[1]) === "restore")
    const reconcile = host.exec.mock.calls.findIndex((call) => call[1].includes("--retire-only"))
    expect(restore).toBeGreaterThan(reconcile)
    expect(fs.readFileSync(f.p("/boot/config/go"), "utf8")).toContain("# preserve unrelated boot state")
    expect(fs.existsSync(f.p(`${rootPath}/activation.json`))).toBe(false)
  })
  it("invokes the fixed root effects through the established installer's CLI and existing journal", async () => {
    const f = fixture()
    f.staged()
    const module = await import("../../../../deploy/unraid/docker-man-template-transaction.mjs")
    const journalPath = f.p("/boot/config/custom/ouro-butler/docker-man-template-transaction.json")
    const targetPath = f.p("/boot/config/plugins/dockerMan/templates-user/my-ouro-butler.xml")
    f.write("/source/sanctuary.xml", `<?xml version="1.0"?>\n<Container version="2"><Name>ouro-butler</Name><Repository>ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.816</Repository><TemplateURL>https://raw.githubusercontent.com/ourostack/ouroboros/main/deploy/unraid/sanctuary.xml</TemplateURL><Icon>https://raw.githubusercontent.com/ourostack/ouroboros/main/assets/ouroboros.png</Icon><WebUI/><Config Target="/run/ouro-authority" Type="Path" Mode="ro">/run/ouro-authority</Config></Container>`)
    f.write("/boot/config/plugins/dockerMan/templates-user/my-ouro-butler.xml", "old-template")
    fs.mkdirSync(path.dirname(path.dirname(journalPath)), { recursive: true, mode: 0o700 })
    const options = { targetPath, journalPath, expectedUid: process.getuid!(), expectedGid: process.getgid!(), waitForOlderWork: () => undefined, RootLifecycle: SanctuaryAuthorityRootLifecycle, rootLifecycleOptions: f.rootOptions }
    module.prepareDockerManTemplateTransaction({ ...f.transaction, sourceTemplatePath: f.p("/source/sanctuary.xml"), reviewedManifestDigest: digest("manifest"), canonicalVersionTag: "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.816" }, options)
    await expect(module.runDockerManTemplateTransactionCli(["authority-install"], { ...options, waitForOlderWork: () => { throw new Error("root driver busy") } }, () => undefined)).rejects.toThrow("root driver busy")
    expect(JSON.parse(fs.readFileSync(journalPath, "utf8")).authority).toBeUndefined()
    // Missing human-entered token interrupts the concrete third effect. Its
    // pending intent, not a mock effect log, must survive for exact retry.
    await expect(module.runDockerManTemplateTransactionCli(["authority-install"], options, () => undefined)).rejects.toThrow(/ENOENT/u)
    const journal = JSON.parse(fs.readFileSync(journalPath, "utf8"))
    expect(journal.authority.completed.map((entry: { step: string }) => entry.step)).toEqual(["freeze-resident", "stage-authority"])
    expect(journal.authority.pending.step).toBe("verify-token-rotation")
    expect(() => module.markDockerManTemplateTransactionCommitting(options)).toThrow(/authority/u)
  })
})

describe("fresh install: no predecessor resident, token or cursor", () => {
  function freshFixture() {
    const f = fixture()
    Object.assign(f.request, { predecessorContract: "none" })
    f.transaction.rollbackImageId = null as unknown as string
    const lifecycle = f.staged()
    f.createTarget()
    f.write(`${rootPath}/incoming-token`, "123:newTokenabcdefghijklmnopqrstuvwxyz")
    const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async () => new Response(JSON.stringify({ ok: true, result: { id: 123 } }), { status: 200 }))
    let gone = false
    const original = host.exec.getMockImplementation()!
    host.exec.mockImplementation((file: string, args: string[], options?: { input?: string }) => {
      if (file === "/usr/bin/docker" && args[0] === "rm") { gone = true; return "" }
      if (file === "/usr/bin/docker" && args[0] === "ps" && gone) return ""
      return original(file, args, options)
    })
    return { ...f, lifecycle, fetch, isGone: () => gone }
  }
  async function installFresh(f: ReturnType<typeof freshFixture>) {
    for (const step of ["freeze-resident", "stage-authority", "verify-token-rotation", "transfer-cursor", "remove-resident-token"]) {
      await f.lifecycle.effect(step).apply()
      expect(await f.lifecycle.effect(step).readback()).toBe(f.lifecycle.effect(step).afterDigest)
    }
    const epochRoot = `${rootPath}/epochs/fixture-epoch`
    const epoch = JSON.parse(fs.readFileSync(f.p(`${epochRoot}/epoch.json`), "utf8"))
    host.cursor.mockResolvedValue({ keyId: "fixture-epoch", botId: "123", publicKeyDigest: epoch.publicKeyDigest, cursor: 0 })
    host.spawn.mockImplementation(() => {
      f.write(`${epochRoot}/authority.lock`, "45678")
      f.write("/proc/45678/status", `Uid:\t${process.getuid!()}\t${process.getuid!()}\t${process.getuid!()}\t${process.getuid!()}\n`)
      f.write("/proc/45678/cmdline", `${f.p("/usr/local/bin/node")}\0${f.p(`${rootPath}/package/dist/heart/daemon/sanctuary-telegram-authority-entry.js`)}\0--config\0${f.p(`${rootPath}/active.json`)}\0`)
      f.write(`${epochRoot}/readiness.json`, { status: "ready", botId: "123", publicKeyDigest: epoch.publicKeyDigest })
      return { unref: vi.fn(), once: vi.fn() }
    })
    for (const step of ["start-gateway", "configure-resident", "start-resident", "verify-install"]) await f.lifecycle.effect(step).apply()
    fs.rmSync(f.p("/proc/45678"), { recursive: true })
    return { epochRoot, epoch }
  }
  it("installs with a zero cursor, probes only the new token and never snapshots a predecessor vault", async () => {
    const f = freshFixture()
    expect(f.lifecycle.plan().predecessorContract).toBe("none")
    const { epochRoot, epoch } = await installFresh(f)
    expect(epoch).toMatchObject({ previousTokenDigest: null, revokedTokenStatus: null, predecessorCursor: 0 })
    expect(JSON.parse(fs.readFileSync(f.p(`${epochRoot}/migration.json`), "utf8"))).toMatchObject({ predecessorContract: "none", rollbackImageId: null, predecessorCursor: 0 })
    expect(fs.existsSync(f.p(`${epochRoot}/previous-token`))).toBe(false)
    expect(f.fetch.mock.calls.map((call) => String(call[0]))).toEqual(["https://api.telegram.org/bot123:newTokenabcdefghijklmnopqrstuvwxyz/getMe"])
    expect(host.exec.mock.calls.some((call) => call[1][0] === "run" && vaultOp(call[1]) === "snapshot")).toBe(false)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/activation.json`), "utf8"))).toMatchObject({ state: "active", rollbackImageId: null })
  })
  it("rolls back to nothing: retires the epoch, keeps the token in root custody and removes the resident it created", async () => {
    const f = freshFixture()
    const { epochRoot } = await installFresh(f)
    await expect(f.lifecycle.effect("rollback:restore-resident").apply()).rejects.toThrow(/must retire/u)
    await expect(f.lifecycle.effect("rollback:verify-rollback").apply()).rejects.toThrow(/readback failed/u)
    f.setRunning(false)
    for (const step of ["freeze-resident", "retire-registrations", "reconcile-executions", "stop-gateway", "end-epoch", "restore-token-cursor", "restore-resident", "verify-rollback"]) {
      const effect = f.lifecycle.effect(`rollback:${step}`)
      await effect.apply()
      expect(await effect.readback()).toBe(effect.afterDigest)
    }
    expect(f.isGone()).toBe(true)
    expect(host.exec.mock.calls.filter((call) => call[1][0] === "rm").map((call) => call[1])).toEqual([["rm", "--force", "ouro-butler"]])
    expect(host.exec.mock.calls.some((call) => call[1][0] === "run" && vaultOp(call[1]) === "restore")).toBe(false)
    expect(JSON.parse(fs.readFileSync(f.p(`${epochRoot}/rollback.json`), "utf8"))).toEqual({ epochId: "fixture-epoch", state: "retired" })
    expect(fs.readFileSync(f.p(`${epochRoot}/current-token`), "utf8")).toBe("123:newTokenabcdefghijklmnopqrstuvwxyz")
    // Re-running removal once the resident is gone is a no-op.
    await f.lifecycle.effect("rollback:restore-resident").apply()
    expect(host.exec.mock.calls.filter((call) => call[1][0] === "rm")).toHaveLength(1)
  })
  it("refuses to remove a resident whose image changed", async () => {
    const f = freshFixture()
    await installFresh(f)
    f.setRunning(false)
    for (const step of ["freeze-resident", "retire-registrations", "reconcile-executions", "stop-gateway", "end-epoch"]) await f.lifecycle.effect(`rollback:${step}`).apply()
    const removal = f.lifecycle.effect("rollback:restore-resident")
    expect(await removal.readback()).not.toBe(removal.afterDigest)
    alterDocker((args, value) => args[0] === "inspect" ? value.replace(digest("new-image"), digest("other-image")) : value)
    await expect(f.lifecycle.effect("rollback:restore-resident").apply()).rejects.toThrow(/image changed/u)
  })
  it("refuses an installed authority, a non-fresh null rollback image and an unknown contract", async () => {
    const f = freshFixture()
    f.write(`${rootPath}/active.json`, { previous: true })
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/found an installed authority/u)
    fs.unlinkSync(f.p(`${rootPath}/active.json`))
    f.write(`${rootPath}/activation.json`, { previous: true })
    await expect(f.lifecycle.effect("freeze-resident").apply()).rejects.toThrow(/found an installed authority/u)
    f.write(`${rootPath}/request.json`, { ...f.request, predecessorContract: "canonical-pre-gateway" })
    expect(() => new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)).toThrow(/request is invalid/u)
    const { predecessorContract: _omitted, ...migration } = f.request as typeof f.request & { predecessorContract?: string }
    f.write(`${rootPath}/request.json`, migration)
    expect(() => new SanctuaryAuthorityRootLifecycle(f.transaction, f.rootOptions)).toThrow(/image identity is invalid/u)
  })
})
describe("in-place authority upgrade", () => {
  const currentReference = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.830"
  const nextReference = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.835"
  /** A release from the Butler's own repo. */
  const ownReference = "ghcr.io/ourostack/butler:0.2.0-alpha.1"
  const programs = [
    "dist/heart/daemon/sanctuary-telegram-authority-entry.js",
    "dist/heart/daemon/sanctuary-host-supervisor-entry.js",
    "dist/heart/daemon/sanctuary-authority-root-lifecycle.js",
    "dist/heart/daemon/sanctuary-authority-installation.js",
    "deploy/unraid/sanctuary-host-launcher.sh",
    "deploy/unraid/sanctuary-authority-service.sh",
  ]
  // The upgraded package understands the cgroup keep child (0.1.0-alpha.837+); the
  // fixture's installed predecessor package does not.
  const next = (name: string) => `next ${name} ouro-keep`
  const steps = ["stop", "switch", "resident", "migrate", "start"] as const
  const records = ["request.json", "package-manifest.json", "active.json", "activation.json", "epochs/fixture-epoch/migration.json", "epochs/fixture-epoch/stage.json", "epochs/fixture-epoch/configured.json"]
  let upgradeSnapshot: DirectorySnapshot | null = null
  const upgradeManifest = JSON.stringify({
    schemaVersion: 1,
    files: Object.fromEntries(programs.map((name) => [name, { digest: digest(next(name)), mode: 0o700 }])),
  })
  const upgradeManifestDigest = digest(upgradeManifest)
  async function upgradeFixture(overrideSnapshot?: DirectorySnapshot) {
    let f: Awaited<ReturnType<typeof installedStoppedGatewayFixture>>
    let nextRequest: typeof f.request
    const activeSnapshot = overrideSnapshot ?? upgradeSnapshot
    if (activeSnapshot) {
      const base = fixture({ prefix: materializeSnapshot(activeSnapshot), running: true, target: true, tokenPresent: false })
      f = attachPreparedMocks(base, base.lifecycle)
      nextRequest = { ...f.request, packageDigest: upgradeManifestDigest }
    } else {
      f = await installedStoppedGatewayFixture()
      f.publish()
      for (const name of programs) {
        f.write(`${rootPath}/incoming-package/${name}`, next(name))
        fs.chmodSync(f.p(`${rootPath}/incoming-package/${name}`), 0o700)
      }
      nextRequest = { ...f.request, packageDigest: upgradeManifestDigest }
      f.write(`${rootPath}/incoming-package-manifest.json`, upgradeManifest)
      f.write(`${rootPath}/incoming-request.json`, nextRequest)
      upgradeSnapshot = snapshotDirectory(f.rootOptions.prefix)
    }
    const resident = { image: digest("new-image"), reference: currentReference, running: true, exists: true, healthy: "healthy" }
    const bundleOps: string[] = []
    let pendingMigration = false
    /** `notHis` is what find prints after a failed chown: a file that isn't the Butler's, nothing, or null when find fails too. */
    const failing: { chowns: number; bundle: number; notHis: string | null } = { chowns: 0, bundle: 0, notHis: "" }
    const original = host.exec.getMockImplementation()!
    host.exec.mockImplementation((file: string, args: string[], options?: { input?: string }) => {
      if (file === "/bin/chown") {
        if (failing.chowns > 0 && failing.chowns-- > 0) throw new Error("chown: cannot access 'state/tmp': No such file or directory")
        return ""
      }
      if (file === "/usr/bin/find") {
        if (failing.notHis === null) throw new Error("find: failed")
        return failing.notHis
      }
      if (file.endsWith("/usr/local/bin/node") && String(args[0]).endsWith("migrate-sanctuary-bundle.mjs")) {
        const operation = args[args.indexOf("--operation") + 1]!
        if (operation === "status" && pendingMigration) return JSON.stringify({ state: "rollback" })
        if (operation !== "status") bundleOps.push(operation)
        if (failing.bundle > 0 && failing.bundle-- > 0) throw new Error("spawn EAGAIN")
        if (operation === "migrate") pendingMigration = true
        else if (!pendingMigration) throw new Error(`${operation} found no pending Sanctuary bundle transaction`)
        else pendingMigration = false
        return "{}"
      }
      if (file === "/usr/bin/docker") {
        if (entrypointInspect(args)) return entrypointOf(args[4]!)
        if (args[0] === "image") return `${digest("next-image")}\n`
        if (args[0] === "rm") { resident.exists = false; return "" }
        if (args[0] === "create") {
          resident.exists = true
          resident.running = false
          resident.reference = String(args.at(-1))
          resident.image = resident.reference === nextReference || resident.reference === ownReference ? digest("next-image") : digest("new-image")
          return "created\n"
        }
        if (args[0] === "ps") return resident.exists ? `${JSON.stringify({ Names: "ouro-butler" })}\n` : ""
        if (args[0] === "inspect") return JSON.stringify([{
          Name: "/ouro-butler", Image: resident.image, State: { Running: resident.running, Health: { Status: resident.healthy } },
          Config: { User: "10001:10001", Env: [], Image: resident.reference },
          Mounts: [{ Source: bundle, Destination: "/home/ouro/AgentBundles/sanctuary.ouro", RW: true }, { Source: "/run/ouro-authority", Destination: "/run/ouro-authority", RW: false }],
        }])
        if (args[0] === "stop") { resident.running = false; return "" }
        if (args[0] === "start") { resident.running = true; return "" }
      }
      return original(file, args, options)
    })
    vi.spyOn(process, "kill").mockImplementation(() => { fs.rmSync(f.p("/proc/45678"), { recursive: true, force: true }); return true })
    const snapshot = () => ({
      records: records.map((name) => fs.readFileSync(f.p(`${rootPath}/${name}`), "utf8")),
      packages: programs.map((name) => fs.existsSync(f.p(`${rootPath}/package/${name}`)) ? fs.readFileSync(f.p(`${rootPath}/package/${name}`), "utf8") : null),
      boot: fs.readFileSync(f.p("/boot/config/custom/ouro-authority/start.sh"), "utf8"),
      epoch: readEpoch(f),
    })
    const lifecycleFor = () => new SanctuaryAuthorityRootLifecycle(JSON.parse(fs.readFileSync(f.p(`${rootPath}/activation.json`), "utf8")), f.rootOptions)
    // The installed package can take a rollback across a change of the Butler's name (it has #1983 and M2 step 4b).
    const renameReady = (markers: readonly (readonly [string, string])[] = BUTLER_RENAME_PREDECESSOR_MARKERS) => { for (const [file, marker] of markers) f.write(`${rootPath}/package/${file}`, `/* ${marker} */`) }
    return { ...f, resident, bundleOps, failing, nextRequest, manifest: upgradeManifest, snapshot, lifecycleFor, renameReady, setPending: (value: boolean) => { pendingMigration = value } }
  }
  function readEpoch(f: { p: (name: string) => string }) {
    const epoch = JSON.parse(fs.readFileSync(f.p(`${rootPath}/epochs/fixture-epoch/epoch.json`), "utf8"))
    return { packageDigest: epoch.packageDigest, tokenDigest: epoch.tokenDigest, publicKeyDigest: epoch.publicKeyDigest, predecessorCursor: epoch.predecessorCursor, state: epoch.state }
  }

  it("takes an image from the Butler's own repo, and refuses one from anywhere else", async () => {
    const f = await upgradeFixture()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: "ghcr.io/ourostack/not-butler:0.2.0-alpha.1" })).rejects.toThrow()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: ownReference })
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/activation.json`), "utf8"))).toMatchObject({ targetImageId: digest("next-image"), rollbackImageId: digest("new-image"), state: "active" })
  })

  it("moves the installed authority to the new package and image, keeping its epoch, token and cursor", async () => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    f.write(`${rootPath}/incoming-token`, "123:staleCopyabcdefghijklmnopqrstuvwxyz")
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/activation.json`), "utf8"))).toEqual({ targetImageId: digest("next-image"), rollbackImageId: digest("new-image"), state: "active", epochId: "fixture-epoch" })
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/request.json`), "utf8"))).toEqual(f.nextRequest)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/active.json`), "utf8")).packageManifestDigest).toBe(f.nextRequest.packageDigest)
    expect(readEpoch(f)).toEqual({ ...before.epoch, packageDigest: f.nextRequest.packageDigest })
    expect(programs.map((name) => fs.readFileSync(f.p(`${rootPath}/package/${name}`), "utf8"))).toEqual(programs.map(next))
    expect(fs.readFileSync(f.p("/boot/config/custom/ouro-authority/start.sh"), "utf8")).toBe(next("deploy/unraid/sanctuary-authority-service.sh"))
    expect(f.resident).toMatchObject({ image: digest("next-image"), reference: nextReference, running: true })
    expect(f.bundleOps).toEqual(["migrate", "commit"])
    for (const leftover of ["upgrade.json", "upgrade-previous", "package-next", "incoming-token"]) expect(fs.existsSync(f.p(`${rootPath}/${leftover}`))).toBe(false)
    fs.rmSync(f.p("/proc/45678"), { recursive: true })
    await expect(f.lifecycleFor().boot()).resolves.toBe(true)
  })

  describe("the replay window directory across the recursive ownership restore", () => {
    const chowns = () => host.exec.mock.calls.filter(([file]: [string]) => file === "/bin/chown").map(([, args]: [string, string[]]) => args)
    it("puts state/replay back under root, read-only to the Butler, and drops any window file, after the recursive chown", async () => {
      const f = await upgradeFixture()
      f.write(`${bundle}/state/replay/window.json`, JSON.stringify({ friends: {} }))
      f.write(`${bundle}/state/replay/notices.ndjson`, "")
      fs.chmodSync(f.p(`${bundle}/state/replay`), 0o775)
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
      const calls = chowns()
      const recursive = calls.findIndex((args) => args[0] === "-R")
      const reassert = calls.findIndex((args) => args.join(" ") === `-h 0:0 ${f.p(`${bundle}/state/replay`)}`)
      expect(recursive).toBeGreaterThanOrEqual(0)
      expect(reassert).toBeGreaterThan(recursive)
      expect(fs.statSync(f.p(`${bundle}/state/replay`)).mode & 0o777).toBe(0o755)
      // A window never survives an upgrade (the gate opens and closes its own), so nothing the Butler could have forged is kept as root's.
      expect(fs.existsSync(f.p(`${bundle}/state/replay/window.json`))).toBe(false)
      expect(fs.existsSync(f.p(`${bundle}/state/replay/notices.ndjson`))).toBe(true)
    })

    it("still restores the directory when the Butler left a directory where window.json belongs, and removes it", async () => {
      const f = await upgradeFixture()
      f.write(`${bundle}/state/replay/window.json/inner.txt`, "x")
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
      expect(chowns().some((args) => args.join(" ") === `-h 0:0 ${f.p(`${bundle}/state/replay`)}`)).toBe(true)
      expect(fs.statSync(f.p(`${bundle}/state/replay`)).mode & 0o777).toBe(0o755)
      expect(fs.existsSync(f.p(`${bundle}/state/replay/window.json`))).toBe(false)
    })

    it("restores ownership before it removes anything, so a failed removal cannot leave the directory Butler-owned", async () => {
      const f = await upgradeFixture()
      f.write(`${bundle}/state/replay/window.json`, "{}")
      const order: string[] = []
      const realRm = fs.rmSync
      vi.spyOn(fs, "rmSync").mockImplementation(((target: fs.PathLike, options?: fs.RmOptions) => {
        if (String(target).endsWith("state/replay/window.json")) {
          order.push(`rm:${JSON.stringify(options)}`)
          throw new Error("EPERM")
        }
        return realRm(target, options)
      }) as typeof fs.rmSync)
      const chmod = vi.spyOn(fs, "chmodSync")
      await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow("EPERM")
      expect(chowns().some((args) => args.join(" ") === `-h 0:0 ${f.p(`${bundle}/state/replay`)}`)).toBe(true)
      expect(chmod).toHaveBeenCalledWith(f.p(`${bundle}/state/replay`), 0o755)
      expect(order).toEqual([`rm:${JSON.stringify({ force: true, recursive: true })}`])
    })

    it("does nothing for a bundle without a replay directory, or where state/replay is a symlink", async () => {
      const f = await upgradeFixture()
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
      expect(chowns().filter((args) => args[0] === "-h")).toEqual([])
      host.exec.mockClear()
      const g = await upgradeFixture()
      fs.mkdirSync(g.p(`${bundle}/state`), { recursive: true })
      fs.symlinkSync("/elsewhere", g.p(`${bundle}/state/replay`))
      await g.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
      expect(chowns().filter((args) => args[0] === "-h")).toEqual([])
    })
  })

  describe("grants live in the trust directory, not the bundle", () => {
    const chowns = () => host.exec.mock.calls.filter(([file]: [string]) => file === "/bin/chown").map(([, args]: [string, string[]]) => args.join(" "))
    it("leaves state/a2a to the resident after the recursive chown: no grant file in the bundle is put under root", async () => {
      const f = await upgradeFixture()
      f.write(`${bundle}/state/a2a/pins/pin.json`, "{}")
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
      expect(chowns().some((args) => args.includes("state/a2a"))).toBe(false)
      expect(chowns().filter((args) => args.startsWith("-h "))).toEqual([`-h 0:0 ${f.p(`${bundle}/state/replay`)}`].filter(() => fs.existsSync(f.p(`${bundle}/state/replay`))))
    })

    it("refuses state/replay when state itself is a link to somewhere else", () => withPhaseReport("state link", async (mark) => {
      const f = await upgradeFixture()
      mark("fixture")
      const elsewhere = fs.mkdtempSync(path.join(os.tmpdir(), "elsewhere-"))
      fs.mkdirSync(`${elsewhere}/replay`)
      fs.writeFileSync(`${elsewhere}/replay/window.json`, "{}")
      fs.mkdirSync(path.dirname(f.p(`${bundle}/state`)), { recursive: true })
      fs.rmSync(f.p(`${bundle}/state`), { recursive: true, force: true })
      fs.symlinkSync(elsewhere, f.p(`${bundle}/state`))
      try {
        await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
        mark("upgrade")
        expect(chowns().filter((args) => args.startsWith("-h "))).toEqual([])
        expect(fs.existsSync(`${elsewhere}/replay/window.json`)).toBe(true)
      } finally { fs.rmSync(elsewhere, { recursive: true, force: true }) }
    }))

    it("refuses a state/replay that is a regular file", async () => {
      const f = await upgradeFixture()
      fs.mkdirSync(f.p(`${bundle}/state`), { recursive: true })
      fs.writeFileSync(f.p(`${bundle}/state/replay`), "x")
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
      expect(chowns().filter((args) => args.startsWith("-h "))).toEqual([])
    })
  })

  it("cannot roll back a completed upgrade: the journal and the predecessor's records are already gone", async () => {
    const f = await upgradeFixture()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(false)
    expect(f.resident.image).toBe(digest("next-image"))
  })

  it("holds the commit open when asked, rolls back exactly from that point, and commits when resumed", async () => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    expect(f.bundleOps).toEqual(["migrate"])
    expect(f.resident).toMatchObject({ image: digest("next-image"), running: true })
    expect(fs.existsSync(f.p(`${rootPath}/upgrade.json`))).toBe(true)
    expect(fs.existsSync(f.p(`${rootPath}/upgrade-previous`))).toBe(true)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    expect(f.snapshot()).toEqual(before)
    expect(f.resident).toMatchObject({ image: digest("new-image"), reference: currentReference, running: true })
    await f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    await f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(f.bundleOps.slice(-1)).toEqual(["commit"])
    for (const leftover of ["upgrade.json", "upgrade-previous", "package-next"]) expect(fs.existsSync(f.p(`${rootPath}/${leftover}`))).toBe(false)
  })

  it.each(steps)("rolls back exactly after the %s step and can upgrade again", async (step) => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: step })).rejects.toThrow(`stopped after ${step}`)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    expect(f.snapshot()).toEqual(before)
    expect(f.resident).toMatchObject({ image: digest("new-image"), reference: currentReference, running: true })
    for (const leftover of ["upgrade.json", "upgrade-previous", "package-next"]) expect(fs.existsSync(f.p(`${rootPath}/${leftover}`))).toBe(false)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(false)
    await f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(f.resident.image).toBe(digest("next-image"))
  })

  it("rolls an interrupted upgrade back at boot and resumes one when rerun", async () => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "resident" })).rejects.toThrow(/resident/u)
    await expect(f.lifecycleFor().boot()).resolves.toBe(true)
    expect(f.snapshot()).toEqual(before)
    await expect(f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "switch" })).rejects.toThrow(/switch/u)
    await f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(readEpoch(f).packageDigest).toBe(f.nextRequest.packageDigest)
  })

  it("gives a rolled-back predecessor 15 minutes to become healthy, but the forward start only 5 (the 945 rollback to 911)", async () => {
    const f = await upgradeFixture()
    vi.useFakeTimers()
    let healthyAt = Number.POSITIVE_INFINITY
    Object.defineProperty(f.resident, "healthy", { get: () => Date.now() >= healthyAt ? "healthy" : "starting" })
    const forwardStart = Date.now()
    const forward = f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    const forwardFailed = expect(forward).rejects.toThrow(/readback timed out/u)
    await vi.advanceTimersByTimeAsync(100)
    vi.setSystemTime(forwardStart + 299_800)
    await vi.advanceTimersByTimeAsync(100)
    await vi.advanceTimersByTimeAsync(100)
    await forwardFailed
    const rollbackStart = Date.now()
    healthyAt = rollbackStart + 8 * 60_000
    const rollback = f.lifecycleFor().rollbackUpgrade()
    await vi.advanceTimersByTimeAsync(100)
    vi.setSystemTime(rollbackStart + 8 * 60_000 - 200)
    await vi.advanceTimersByTimeAsync(100)
    await vi.advanceTimersByTimeAsync(100)
    await expect(rollback).resolves.toBe(true)
    expect(f.resident.reference).toBe(currentReference)
  })

  it("lets only a rollback continue a rollback that stopped partway", async () => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "start" })).rejects.toThrow(/start/u)
    host.cursor.mockRejectedValueOnce(new Error("gateway not ready yet"))
    await expect(f.lifecycleFor().rollbackUpgrade()).rejects.toThrow(/not ready/u)
    expect(JSON.parse(fs.readFileSync(f.p(`${rootPath}/upgrade.json`), "utf8")).rollingBack).toBe(true)
    await expect(f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(/rollback is pending/u)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    expect(f.snapshot()).toEqual(before)
  })

  it("refuses a journal whose rollback marker is not the literal true", async () => {
    const f = await upgradeFixture()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "stop" })).rejects.toThrow(/stop/u)
    const journal = JSON.parse(fs.readFileSync(f.p(`${rootPath}/upgrade.json`), "utf8"))
    f.write(`${rootPath}/upgrade.json`, { ...journal, rollingBack: "yes" })
    await expect(f.lifecycleFor().rollbackUpgrade()).rejects.toThrow(/journal is invalid/u)
  })

  it("refuses a null rollback image outside a fresh install and an upgrade that changes the predecessor contract", async () => {
    const f = await upgradeFixture()
    f.write(`${rootPath}/incoming-request.json`, { ...f.nextRequest, predecessorContract: "none" })
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(/authority identity/u)
    f.write(`${rootPath}/incoming-request.json`, f.nextRequest)
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "stop" })).rejects.toThrow(/stop/u)
    const journal = JSON.parse(fs.readFileSync(f.p(`${rootPath}/upgrade.json`), "utf8"))
    f.write(`${rootPath}/upgrade.json`, { ...journal, from: { ...journal.from, rollbackImageId: null } })
    await expect(f.lifecycleFor().rollbackUpgrade()).rejects.toThrow(/journal is invalid/u)
  })

  it("keeps a recorded bundle migration authoritative and retries a rollback whose bundle is already back", async () => {
    const f = await upgradeFixture()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "migrate" })).rejects.toThrow(/migrate/u)
    f.setPending(false)
    await expect(f.lifecycleFor().rollbackUpgrade()).rejects.toThrow(/no pending/u)
    f.setPending(true)
    host.cursor.mockRejectedValueOnce(new Error("gateway not ready yet"))
    await expect(f.lifecycleFor().rollbackUpgrade()).rejects.toThrow(/not ready/u)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    expect(f.bundleOps.filter((operation) => operation === "finalize-rollback")).toHaveLength(3)
  })

  // The bundle's commit and its final rollback delete their record, then hand the bundle back to the resident. A process
  // killed in between left a journal that neither a commit nor a rollback could finish, and the rollback had stopped the Butler.
  const killedWhileClosing = async (closing: string, rollingBack: boolean) => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    const journal = JSON.parse(fs.readFileSync(f.p(`${rootPath}/upgrade.json`), "utf8"))
    f.write(`${rootPath}/upgrade.json`, { ...journal, closing, ...(rollingBack ? { rollingBack: true } : {}) })
    f.setPending(false)
    return { f, before }
  }

  it.each(["upgrade-rollback", "held upgrade", "boot"])("finishes a commit that was killed after the bundle's record was gone (%s)", async (by) => {
    const { f } = await killedWhileClosing("commit", false)
    if (by === "boot") await expect(f.lifecycleFor().boot()).resolves.toBe(true)
    else if (by === "held upgrade") await f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    else await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(false)
    expect(f.resident).toMatchObject({ image: digest("next-image"), running: true })
    for (const leftover of ["upgrade.json", "upgrade-previous"]) expect(fs.existsSync(f.p(`${rootPath}/${leftover}`))).toBe(false)
  })

  it("finishes a rollback that was killed after the bundle was back", async () => {
    const { f, before } = await killedWhileClosing("finalize-rollback", true)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    expect(f.snapshot()).toEqual(before)
  })

  it("commits when the running Butler deletes a file while his folder is given back to him", async () => {
    const f = await upgradeFixture()
    const next = { targetImageId: digest("next-image"), imageReference: nextReference }
    await f.lifecycle.upgrade({ ...next, holdCommit: true })
    f.failing.chowns = 1
    await f.lifecycleFor().upgrade(next)
    expect(f.failing.chowns).toBe(0)
    expect(f.resident).toMatchObject({ image: digest("next-image"), running: true })
    for (const leftover of ["upgrade.json", "upgrade-previous"]) expect(fs.existsSync(f.p(`${rootPath}/${leftover}`))).toBe(false)
  })

  it.each([["a file is left that isn't his", "/bundle/state/x\n"], ["what is left can't be read", null]])("finishes a commit whose last step failed after the bundle's record was gone, and never rolls it back: %s", async (_why, notHis) => {
    const f = await upgradeFixture()
    const next = { targetImageId: digest("next-image"), imageReference: nextReference }
    await f.lifecycle.upgrade({ ...next, holdCommit: true })
    f.failing.chowns = 1
    f.failing.notHis = notHis
    await expect(f.lifecycleFor().upgrade(next)).rejects.toThrow(/chown/u)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(false)
    expect(f.resident).toMatchObject({ image: digest("next-image"), running: true })
    expect(fs.existsSync(f.p(`${rootPath}/upgrade.json`))).toBe(false)
  })

  it("can still roll back a commit that failed before it touched the bundle's record", async () => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    const next = { targetImageId: digest("next-image"), imageReference: nextReference }
    await f.lifecycle.upgrade({ ...next, holdCommit: true })
    f.failing.bundle = 1
    await expect(f.lifecycleFor().upgrade(next)).rejects.toThrow(/EAGAIN/u)
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    expect(f.snapshot()).toEqual(before)
  })

  it("still refuses a commit whose record was never there, and an unknown closing step", async () => {
    const f = await upgradeFixture()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    f.setPending(false)
    for (let again = 0; again < 2; again += 1) await expect(f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(/no pending/u)
    const journal = JSON.parse(fs.readFileSync(f.p(`${rootPath}/upgrade.json`), "utf8"))
    expect(journal).not.toHaveProperty("closing")
    f.write(`${rootPath}/upgrade.json`, { ...journal, closing: "seed" })
    await expect(f.lifecycleFor().rollbackUpgrade()).rejects.toThrow(/journal is invalid/u)
  })

  it("resumes a switch interrupted after the package moved and a recreation interrupted after removal", async () => {
    const f = await upgradeFixture()
    const rename = fs.renameSync
    let failConfig = true
    const failure = vi.spyOn(fs, "renameSync").mockImplementation((source, destination) => {
      if (failConfig && String(destination) === f.p(`${rootPath}/active.json`)) { failConfig = false; throw new Error("interrupted config write") }
      return rename(source, destination)
    })
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow("interrupted config write")
    failure.mockRestore()
    expect(fs.existsSync(f.p(`${rootPath}/upgrade-previous/package`))).toBe(true)
    const original = host.exec.getMockImplementation()!
    let failCreate = true
    host.exec.mockImplementation((file: string, args: string[], options?: { input?: string }) => {
      if (failCreate && file === "/usr/bin/docker" && args[0] === "create") { failCreate = false; throw new Error("interrupted create") }
      return original(file, args, options)
    })
    await expect(f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow("interrupted create")
    expect(f.resident.exists).toBe(false)
    await f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(f.resident).toMatchObject({ image: digest("next-image"), running: true })
    expect(programs.map((name) => fs.readFileSync(f.p(`${rootPath}/package/${name}`), "utf8"))).toEqual(programs.map(next))
  })

  // Each create's binds as `source:destination:mode`, whether passed with -v or --mount.
  function createMounts(): string[][] {
    return host.exec.mock.calls.filter(([file, args]) => file === "/usr/bin/docker" && (args as string[])[0] === "create")
      .map(([, args]) => args as string[]).map((args) => args.flatMap((arg, index) => {
        if (arg === "-v") return [args[index + 1]!]
        if (arg !== "--mount") return []
        const fields = Object.fromEntries(args[index + 1]!.split(",").map((field) => [field.split("=")[0], field.split("=")[1] ?? true]))
        expect(fields.type).toBe("bind")
        return [`${fields.src}:${fields.dst}:${fields.readonly ? "ro" : "rw"}`]
      }))
  }
  function createMountFlags(): string[][] {
    return host.exec.mock.calls.filter(([file, args]) => file === "/usr/bin/docker" && (args as string[])[0] === "create")
      .map(([, args]) => args as string[]).map((args) => args.flatMap((arg, index) => (arg === "--mount" ? [args[index + 1]!] : [])))
  }
  const psycheBind = "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro/psyche:/home/ouro/AgentBundles/sanctuary.ouro/psyche:ro"
  const syncBind = "/mnt/user/appdata/ouro-butler/sync:/run/ouro-sync:ro"

  it("recreates the upgraded resident with the read-only bundle sync key mount", async () => {
    const f = await upgradeFixture()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    const mounts = createMounts().at(-1)!
    expect(mounts).toContain(syncBind)
    expect(mounts.indexOf("/mnt/user/appdata/ouro-butler/trust/sanctuary:/etc/ouro/trust/sanctuary:ro")).toBeLessThan(mounts.indexOf(syncBind))
  })

  for (const [release, expected] of [["0.1.0-alpha.991", true], ["0.1.0-alpha.990", false], ["0.1.0-alpha.978", false]] as const) {
    it(`recreates a rolled-back predecessor ${release} ${expected ? "with" : "without"} the sync key mount`, async () => {
      const f = await upgradeFixture()
      f.resident.reference = `ghcr.io/ourostack/ouroboros-butler:${release}`
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
      await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
      expect(createMounts().at(-1)!.includes(syncBind)).toBe(expected)
    })
  }

  describe("predecessorHasBundleSync", () => {
    const ref = (tag: string) => `ghcr.io/ourostack/ouroboros-butler:${tag}`
    it("is true for alpha 991 or later, for a release without a prerelease tag and for every release from his own repo", () => {
      for (const tag of ["0.1.0-alpha.991", "0.1.0-alpha.1200", "0.1.0", "0.2.3", "0.2.0-alpha.1", "0.10.0-beta.1", "1.0.0-rc.1"]) expect(predecessorHasBundleSync(ref(tag)), tag).toBe(true)
    })
    it("is false for an earlier alpha and any other tag shape", () => {
      for (const tag of ["0.1.0-alpha.990", "0.1.0-alpha.99", "0.1.0-alpha.991.1", "0.1.1-beta.1", "0.2.0-", "latest", ""]) expect(predecessorHasBundleSync(ref(tag)), tag).toBe(false)
      expect(predecessorHasBundleSync("no-tag-here")).toBe(false)
    })
  })

  it.each([["sanctuary", "butler"], ["butler", "sanctuary"]] as const)("tells the migrate the target image's Butler name, %s to %s", async (running, target) => {
    const f = await upgradeFixture()
    f.renameReady()
    if (running === "butler") butlerImages.add(digest("new-image"))
    if (target === "butler") butlerImages.add(digest("next-image"))
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    const migrate = host.exec.mock.calls.map(([, args]) => args as string[]).find((args) => args.includes("--operation") && args[args.indexOf("--operation") + 1] === "migrate")!
    expect(migrate.slice(migrate.indexOf("--operation"))).toEqual(["--operation", "migrate", "--rollback-image-id", digest("new-image"), "--target-image-id", digest("next-image"), "--butler-name", target])
  })

  it.each([["sanctuary", "butler", ""], ["butler", "sanctuary", "node_modules/@ouro.bot/cli/"]] as const)("refuses to rename the Butler from %s to %s while the installed release can't take the rollback", async (running, target, harnessAt) => {
    const f = await upgradeFixture()
    if (running === "butler") butlerImages.add(digest("new-image"))
    if (target === "butler") butlerImages.add(digest("next-image"))
    // Only one of the two capabilities: an M2 step 4a release.
    f.renameReady([BUTLER_RENAME_PREDECESSOR_MARKERS[0]])
    const before = f.snapshot()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(`would rename the Butler from ${running} to ${target}, but the installed release cannot take a rollback across that rename. Ship a release from after M2 step 4b`)
    expect(fs.existsSync(f.p(`${rootPath}/upgrade.json`))).toBe(false)
    expect(f.snapshot()).toEqual(before)
    expect(f.bundleOps).toEqual([])

    // The harness's half is in the image's own dist, or in node_modules when the image is from the Butler's own repository.
    const [his, [file, marker]] = BUTLER_RENAME_PREDECESSOR_MARKERS
    f.renameReady([his, [`${harnessAt}${file}`, marker]])
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(f.bundleOps).toEqual(["migrate", "commit"])
  })

  it("upgrades without the rename markers while the name stays the same", async () => {
    const f = await upgradeFixture()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(f.bundleOps).toEqual(["migrate", "commit"])
  })

  it("binds the bundle, psyche and trust with --mount, so a missing host folder fails the create instead of appearing empty", async () => {
    const f = await upgradeFixture()
    f.resident.reference = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.978"
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    expect(createMountFlags().at(-1)).toEqual([
      `type=bind,src=${bundle},dst=/home/ouro/AgentBundles/sanctuary.ouro`,
      `type=bind,src=${bundle}/psyche,dst=/home/ouro/AgentBundles/sanctuary.ouro/psyche,readonly`,
      "type=bind,src=/mnt/user/appdata/ouro-butler/trust/sanctuary,dst=/etc/ouro/trust/sanctuary,readonly",
    ])
  })

  it("mounts the host's sanctuary.ouro folder at the butler paths for an image named butler, and back at the sanctuary paths on rollback", async () => {
    const f = await upgradeFixture()
    f.renameReady()
    butlerImages.add(digest("next-image"))
    f.resident.reference = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.978"
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    const upgraded = createMounts().at(-1)!
    expect(upgraded).toContain(`${bundle}:/home/ouro/AgentBundles/butler.ouro:rw`)
    expect(upgraded).toContain("/mnt/user/appdata/ouro-butler/trust/sanctuary:/etc/ouro/trust/butler:ro")
    expect(upgraded.some((mount) => mount.includes("AgentBundles/sanctuary.ouro") || mount.endsWith("/etc/ouro/trust/sanctuary:ro"))).toBe(false)
    expect(fs.existsSync(f.p("/mnt/user/appdata/ouro-butler/agent/butler.ouro"))).toBe(false)
    // The fixture's package manifest does not list the marker files, so they go before the rollback re-verifies the predecessor.
    for (const [file] of BUTLER_RENAME_PREDECESSOR_MARKERS) fs.rmSync(f.p(`${rootPath}/upgrade-previous/package/${file}`))
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    const rolledBack = createMounts().at(-1)!
    expect(rolledBack).toContain(`${bundle}:/home/ouro/AgentBundles/sanctuary.ouro:rw`)
    expect(rolledBack).toContain(psycheBind)
    expect(rolledBack).toContain("/mnt/user/appdata/ouro-butler/trust/sanctuary:/etc/ouro/trust/sanctuary:ro")
  })

  it("finds a host bundle folder named butler.ouro on disk, and keeps sanctuary.ouro when both are there", async () => {
    const f = await upgradeFixture()
    f.renameReady()
    const butlerBundle = "/mnt/user/appdata/ouro-butler/agent/butler.ouro"
    fs.renameSync(f.p(bundle), f.p(butlerBundle))
    butlerImages.add(digest("next-image"))
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(createMounts().at(-1)!).toContain(`${butlerBundle}:/home/ouro/AgentBundles/butler.ouro:rw`)
    const migrations = host.exec.mock.calls.filter(([file, args]) => String(file).endsWith("/usr/local/bin/node") && String((args as string[])[0]).endsWith("migrate-sanctuary-bundle.mjs"))
    expect(migrations.at(-1)![1]).toContain(f.p(butlerBundle))
  })

  it("runs the fenced vault container with the bundle where its image names it, from sanctuary.ouro when both host folders exist", async () => {
    const f = fixture()
    butlerImages.add(digest("new-image"))
    fs.mkdirSync(f.p("/mnt/user/appdata/ouro-butler/agent/butler.ouro"), { recursive: true })
    await f.lifecycle.effect("freeze-resident").apply()
    const vaultArgs = host.exec.mock.calls.find((call) => call[1][0] === "run")![1] as string[]
    expect(vaultArgs).toContain(`type=bind,src=${bundle},dst=/home/ouro/AgentBundles/butler.ouro,readonly`)
  })

  it("recreates the upgraded resident without a separate psyche mount", async () => {
    const f = await upgradeFixture()
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    const creates = createMounts()
    expect(creates.length).toBeGreaterThan(0)
    const mounts = creates[creates.length - 1]!
    expect(mounts.some((mount) => mount.includes("/sanctuary.ouro/psyche"))).toBe(false)
    expect(mounts).toContain("/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro:/home/ouro/AgentBundles/sanctuary.ouro:rw")
    expect(mounts).toContain("/mnt/user/appdata/ouro-butler/trust/sanctuary:/etc/ouro/trust/sanctuary:ro")
  })

  it("recreates a rolled-back predecessor up to alpha.978 with the read-only psyche mount its release expects", async () => {
    const f = await upgradeFixture()
    f.resident.reference = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.978"
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
    const upgraded = createMounts().length
    await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
    const creates = createMounts()
    expect(creates.length).toBe(upgraded + 1)
    const mounts = creates[creates.length - 1]!
    expect(mounts).toContain(psycheBind)
    expect(mounts.indexOf("/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro:/home/ouro/AgentBundles/sanctuary.ouro:rw")).toBeLessThan(mounts.indexOf(psycheBind))
    expect(mounts.indexOf(psycheBind)).toBeLessThan(mounts.indexOf("/mnt/user/appdata/ouro-butler/trust/sanctuary:/etc/ouro/trust/sanctuary:ro"))
    expect(f.resident).toMatchObject({ image: digest("new-image"), reference: "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.978", running: true })
  })

  for (const release of ["0.1.0-alpha.979", "0.1.0-alpha.981"]) {
    it(`recreates a rolled-back M1a-or-later predecessor (${release}) with no psyche mount`, async () => {
      const f = await upgradeFixture()
      f.resident.reference = `ghcr.io/ourostack/ouroboros-butler:${release}`
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, holdCommit: true })
      await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
      const mounts = createMounts().at(-1)!
      expect(mounts.some((mount) => mount.includes("/sanctuary.ouro/psyche"))).toBe(false)
      expect(mounts).toContain("/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro:/home/ouro/AgentBundles/sanctuary.ouro:rw")
      expect(f.resident).toMatchObject({ image: digest("new-image"), reference: `ghcr.io/ourostack/ouroboros-butler:${release}`, running: true })
    })
  }

  describe("predecessorExpectsPsycheMount", () => {
    const ref = (tag: string) => `ghcr.io/ourostack/ouroboros-butler:${tag}`
    it("is true only for an alpha release numbered 978 or lower", () => {
      for (const tag of ["0.1.0-alpha.978", "0.1.0-alpha.877", "0.1.0-alpha.97"]) expect(predecessorExpectsPsycheMount(ref(tag)), tag).toBe(true)
      for (const tag of ["0.1.0-alpha.979", "0.1.0-alpha.981", "0.1.0-alpha.1000"]) expect(predecessorExpectsPsycheMount(ref(tag)), tag).toBe(false)
    })
    it("is false for any other tag shape", () => {
      for (const tag of ["0.2.0", "0.1.0-alpha.978.1", "latest", ""]) expect(predecessorExpectsPsycheMount(ref(tag)), tag).toBe(false)
      expect(predecessorExpectsPsycheMount("no-tag-here")).toBe(false)
      expect(predecessorExpectsPsycheMount("registry:5000/ouroboros-butler:0.1.0-alpha.900")).toBe(true)
    })
  })

  describe("cgroup keep child (D-026)", () => {
    const keep = "/sys/fs/cgroup/ouro-authority/ouro-keep"
    let keepAwareSnapshot: DirectorySnapshot | null = null
    async function keepAware() {
      if (keepAwareSnapshot) {
        const f = await upgradeFixture(keepAwareSnapshot)
        f.resident.image = digest("next-image")
        f.resident.reference = nextReference
        return f
      }
      const f = await upgradeFixture()
      await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
      fs.rmSync(f.p("/proc/45678"), { recursive: true, force: true })
      keepAwareSnapshot = snapshotDirectory(f.rootOptions.prefix)
      return f
    }
    it("keeps the child once the installed package understands it, retrying a reaper race at boot", async () => {
      const f = await keepAware()
      expect(fs.statSync(f.p(keep)).isDirectory()).toBe(true)
      fs.rmSync(f.p(keep), { recursive: true, force: true })
      const mkdir = fs.mkdirSync
      let raced = false
      vi.spyOn(fs, "mkdirSync").mockImplementation(((file, options) => {
        if (!raced && String(file) === f.p(keep)) { raced = true; throw Object.assign(new Error("reaped"), { code: "ENOENT" }) }
        return mkdir(file, options)
      }) as typeof fs.mkdirSync)
      await expect(f.lifecycleFor().boot()).resolves.toBe(true)
      expect(raced).toBe(true)
      expect(fs.statSync(f.p(keep)).isDirectory()).toBe(true)
    })

    it.each([["ENOENT", /reaped/u], ["EACCES", /denied/u]])("stops after repeated %s failures instead of looping", (code, error) => withPhaseReport(`bounded stop ${code}`, async (mark) => {
      const f = await keepAware()
      mark("keepAware")
      fs.rmSync(f.p(keep), { recursive: true, force: true })
      const mkdir = fs.mkdirSync
      vi.spyOn(fs, "mkdirSync").mockImplementation(((file, options) => {
        if (String(file) === f.p(keep)) throw Object.assign(new Error(code === "ENOENT" ? "reaped" : "denied"), { code })
        return mkdir(file, options)
      }) as typeof fs.mkdirSync)
      await expect(f.lifecycleFor().boot()).rejects.toThrow(error)
      mark("boot")
    }))

    it("removes the child and holds Unraid's reaper before starting a predecessor that predates it", async () => {
      const f = await upgradeFixture()
      await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "start" })).rejects.toThrow(/start/u)
      expect(fs.existsSync(f.p(keep))).toBe(true)
      f.write("/run/cgroup2-unraid.pid", "4242\n")
      await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
      expect(fs.existsSync(f.p(keep))).toBe(false)
      expect(process.kill).toHaveBeenCalledWith(4242, "SIGSTOP")
    })

    it.each([[null], ["not-a-pid"], ["4343"]])("tolerates a reaper pid file of %j while holding it", async (pid) => {
      const f = await upgradeFixture()
      await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "start" })).rejects.toThrow(/start/u)
      if (pid !== null) f.write("/run/cgroup2-unraid.pid", pid)
      const kill = vi.mocked(process.kill).getMockImplementation()!
      vi.mocked(process.kill).mockImplementation(((target: number, signal?: string) => {
        if (target === 4343) throw Object.assign(new Error("no such process"), { code: "ESRCH" })
        return kill(target, signal)
      }) as typeof process.kill)
      await expect(f.lifecycleFor().rollbackUpgrade()).resolves.toBe(true)
      expect(fs.existsSync(f.p(keep))).toBe(false)
    })
  })

  it.each([
    ["an invalid image id", { targetImageId: "bad" }, /invalid/u],
    ["an unreviewed image reference", { imageReference: "local/butler:dev" }, /invalid/u],
    ["an unknown rehearsal step", { failAfter: "teleport" }, /invalid/u],
    ["the running image", { targetImageId: digest("new-image") }, /already runs/u],
    ["an image whose identity differs from its reference", { targetImageId: digest("other-image") }, /identity/u],
  ])("refuses %s before changing anything", async (_label, override, error) => {
    const f = await upgradeFixture()
    const before = f.snapshot()
    await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, ...override })).rejects.toThrow(error)
    expect(f.snapshot()).toEqual(before)
    expect(fs.existsSync(f.p(`${rootPath}/upgrade.json`))).toBe(false)
  })

  it.each(["identity", "package", "journal", "template", "reference", "different"])("refuses an upgrade with %s ambiguity", async (fault) => {
    const f = await upgradeFixture()
    if (fault === "identity") f.write(`${rootPath}/incoming-request.json`, { ...f.nextRequest, botId: "124" })
    if (fault === "package") f.write(`${rootPath}/incoming-request.json`, f.request)
    if (fault === "journal") f.write(`${rootPath}/upgrade.json`, { schemaVersion: 1, epochId: "fixture-epoch", completed: ["teleport"] })
    if (fault === "template") f.write("/boot/config/custom/ouro-butler/docker-man-template-transaction.json", "pending")
    if (fault === "reference") f.resident.reference = "local/butler:dev"
    if (fault === "different") await expect(f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "stop" })).rejects.toThrow(/stop/u)
    const reference = fault === "different" ? "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.836" : nextReference
    await expect(f.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: reference })).rejects.toThrow(/identity|installed|journal|installation|reviewed|different/u)
  })

  it("refuses unsafe progress: a resident that will not stop, a wrong recreated image, a changed pin and a bad cursor", async () => {
    const stuck = await upgradeFixture()
    const original = host.exec.getMockImplementation()!
    host.exec.mockImplementation((file: string, args: string[], options?: { input?: string }) => file === "/usr/bin/docker" && args[0] === "stop" ? "" : original(file, args, options))
    await expect(stuck.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(/did not stop/u)

    const wrong = await upgradeFixture()
    const recreate = host.exec.getMockImplementation()!
    host.exec.mockImplementation((file: string, args: string[], options?: { input?: string }) => {
      const value = recreate(file, args, options)
      if (file === "/usr/bin/docker" && args[0] === "create") wrong.resident.image = digest("other-image")
      return value
    })
    await expect(wrong.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(/recreation/u)

    const pin = await upgradeFixture()
    await expect(pin.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "stop" })).rejects.toThrow(/stop/u)
    pin.write(`${rootPath}/incoming-package/${programs[0]}`, "tampered")
    fs.chmodSync(pin.p(`${rootPath}/incoming-package/${programs[0]}`), 0o700)
    await expect(pin.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(/pin/u)

    const cursor = await upgradeFixture()
    const migration = JSON.parse(fs.readFileSync(cursor.p(`${rootPath}/epochs/fixture-epoch/migration.json`), "utf8"))
    await expect(cursor.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference, failAfter: "stop" })).rejects.toThrow(/stop/u)
    cursor.write(`${rootPath}/epochs/fixture-epoch/migration.json`, { ...migration, predecessorCursor: -1 })
    await expect(cursor.lifecycleFor().upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })).rejects.toThrow(/cursor/u)
  })

  it("upgrades a host whose keeper replaced the direct boot line, leaving the go file alone", async () => {
    const f = await upgradeFixture()
    f.write("/boot/config/go", "#!/bin/sh\nsetsid /bin/sh /boot/config/custom/ouro-authority/gateway-supervisor.sh & # ouro-authority-gateway\n")
    await f.lifecycle.upgrade({ targetImageId: digest("next-image"), imageReference: nextReference })
    expect(fs.readFileSync(f.p("/boot/config/go"), "utf8")).not.toContain("start.sh --boot")
    expect(fs.readFileSync(f.p("/boot/config/custom/ouro-authority/start.sh"), "utf8")).toBe(next("deploy/unraid/sanctuary-authority-service.sh"))
  })

  it("dispatches upgrade and upgrade-rollback from the root CLI once older root work has ended", async () => {
    const f = fixture()
    const upgrade = vi.spyOn(SanctuaryAuthorityRootLifecycle.prototype, "upgrade").mockResolvedValue(undefined)
    const rollback = vi.spyOn(SanctuaryAuthorityRootLifecycle.prototype, "rollbackUpgrade").mockResolvedValue(true)
    const wait = vi.spyOn(rootWork, "waitForOlderSanctuaryRootWork").mockResolvedValue(undefined)
    vi.spyOn(process, "getuid").mockReturnValue(0)
    vi.spyOn(process, "getgid").mockReturnValue(0)
    for (const args of [["upgrade"], ["upgrade", digest("x")], ["upgrade", digest("x"), nextReference, "--fail-after"], ["upgrade", digest("x"), nextReference, "--other", "stop"], ["upgrade", digest("x"), nextReference, "--hold-commit", "extra"], ["upgrade-rollback", "extra"]]) await expect(runSanctuaryAuthorityRootCli(args)).rejects.toThrow(/Usage/u)
    const exists = fs.existsSync
    const existsMock = vi.spyOn(fs, "existsSync").mockImplementation((file) => String(file) === `${rootPath}/activation.json` ? false : exists(file))
    await expect(runSanctuaryAuthorityRootCli(["upgrade", digest("x"), nextReference])).rejects.toThrow(/not active/u)
    await expect(runSanctuaryAuthorityRootCli(["upgrade-rollback"])).rejects.toThrow(/not active/u)
    existsMock.mockRestore()
    f.write(`${rootPath}/activation.json`, f.transaction)
    const lstat = fs.lstatSync, open = fs.openSync, read = fs.readFileSync, realpath = fs.realpathSync, fstat = fs.fstatSync
    const mapped = (file: fs.PathLike) => String(file).startsWith(rootPath) ? f.p(String(file)) : file
    vi.spyOn(fs, "existsSync").mockImplementation((file) => exists(mapped(file)))
    vi.spyOn(fs, "lstatSync").mockImplementation(((file, options) => Object.assign(lstat(mapped(file), options), { uid: 0, gid: 0 })) as typeof fs.lstatSync)
    vi.spyOn(fs, "openSync").mockImplementation((file, flags, mode) => open(mapped(file), flags, mode))
    vi.spyOn(fs, "fstatSync").mockImplementation(((fd, options) => Object.assign(fstat(fd, options), { uid: 0, gid: 0 })) as typeof fs.fstatSync)
    vi.spyOn(fs, "realpathSync").mockImplementation(((file, options) => String(file).startsWith(rootPath) ? file : realpath(file, options)) as typeof fs.realpathSync)
    vi.spyOn(fs, "readFileSync").mockImplementation(((file, options) => read(typeof file === "number" ? file : mapped(file), options)) as typeof fs.readFileSync)
    const write = vi.fn()
    await runSanctuaryAuthorityRootCli(["upgrade", digest("x"), nextReference], write)
    expect(upgrade).toHaveBeenLastCalledWith({ targetImageId: digest("x"), imageReference: nextReference })
    await runSanctuaryAuthorityRootCli(["upgrade", digest("x"), nextReference, "--fail-after", "switch"], write)
    expect(upgrade).toHaveBeenLastCalledWith({ targetImageId: digest("x"), imageReference: nextReference, failAfter: "switch" })
    await runSanctuaryAuthorityRootCli(["upgrade", digest("x"), nextReference, "--hold-commit"], write)
    expect(upgrade).toHaveBeenLastCalledWith({ targetImageId: digest("x"), imageReference: nextReference, holdCommit: true })
    await runSanctuaryAuthorityRootCli(["upgrade-rollback"], write)
    expect(rollback).toHaveBeenCalledOnce()
    expect(write.mock.calls).toEqual([[`{"upgraded":"${nextReference}"}\n`], [`{"upgraded":"${nextReference}"}\n`], [`{"upgraded":"${nextReference}","held":true,"rollbackUndoes":"a rollback puts agent.json, state/attachments/recent.json, state/replay-client/provision.json, skills/*.md and house/HOUSE.md back as they were before the migrate, so edits made to them during the hold are lost"}\n`], ['{"rolledBack":true}\n']])
    let ended = () => undefined as void
    wait.mockReturnValue(new Promise<void>((resolve) => { ended = resolve }))
    const waiting = runSanctuaryAuthorityRootCli(["upgrade-rollback"], write)
    await new Promise((resolve) => setImmediate(resolve))
    expect(rollback).toHaveBeenCalledOnce()
    ended()
    await waiting
    expect(rollback).toHaveBeenCalledTimes(2)
  })
})

describe("root lifecycle failure detail", () => {
  it("keeps the real failure in a root-only file and only names that file", () => {
    const directory = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "root-failure-")))
    roots.push(directory)
    const file = path.join(directory, "lifecycle-failure.log")
    expect(recordSanctuaryRootLifecycleFailure(new Error("boundary failed"), file)).toBe(` Details (root-only): ${file}`)
    expect(recordSanctuaryRootLifecycleFailure("plain failure", file)).toBe(` Details (root-only): ${file}`)
    const text = fs.readFileSync(file, "utf8")
    expect(text).toContain("Error: boundary failed")
    expect(text).toContain(" plain failure\n")
    expect(fs.statSync(file).mode & 0o777).toBe(0o600)
    expect(recordSanctuaryRootLifecycleFailure(new Error("x"), path.join(directory, "missing", "log"))).toBe("")
  })
  it("ends a failure's generic stderr with its code when the failure has one", () => {
    const generic = "Sanctuary root lifecycle failed; inspect the root transaction and repair its failed boundary. Details"
    expect(sanctuaryRootLifecycleFailureText(Object.assign(new Error("private bytes"), { code: "needs-root" }), " Details")).toBe(`${generic}\ncode: needs-root\n`)
    expect(sanctuaryRootLifecycleFailureText(new Error("private bytes"), " Details")).toBe(`${generic}\n`)
    // A Node code such as ENOENT isn't on the card and could say something private about the host: stay generic.
    expect(sanctuaryRootLifecycleFailureText(Object.assign(new Error("private bytes"), { code: "ENOENT" }), " Details")).toBe(`${generic}\n`)
  })
})
