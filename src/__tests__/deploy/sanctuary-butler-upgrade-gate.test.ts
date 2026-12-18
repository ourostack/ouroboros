// The upgrade script's gate wiring: the decision (pass commits, pins and prunes; fail rolls back), argument parsing,
// and a source contract that pins the order the live host depends on (hold, preserve, gate, commit, pin, prune).
import * as fs from "node:fs"
import * as path from "node:path"
import { spawn } from "node:child_process"
import * as os from "node:os"
import { beforeAll, describe, expect, it, vi } from "vitest"

const SCRIPT = path.resolve(__dirname, "../../../deploy/unraid/sanctuary-butler-upgrade.mjs")
// eslint-disable-next-line @typescript-eslint/no-explicit-any
let upgrade: any
let source = ""
beforeAll(async () => {
  upgrade = await import(/* @vite-ignore */ SCRIPT)
  source = fs.readFileSync(SCRIPT, "utf8")
})

function harness(gate: { ok: boolean; detail?: string }, failing: Partial<Record<"commit" | "rollback" | "confirmRollback", boolean>> = {}) {
  const calls: string[] = []
  const step = (name: keyof typeof failing, result?: unknown) => () => { calls.push(name); if (failing[name]) throw new Error(`${name} broke`); return result }
  return {
    calls,
    deps: {
      runGate: () => { calls.push("gate"); return gate },
      commit: step("commit"), rollback: step("rollback"), confirmRollback: step("confirmRollback", "image:prev"),
      pin: () => { calls.push("pin") }, prune: () => { calls.push("prune") },
      log: (line: string) => { calls.push(`log:${line}`) },
    },
  }
}

describe("completeGatedUpgrade", () => {
  it("commits, pins and prunes, in that order, only when the gate passes", () => {
    const h = harness({ ok: true })
    expect(upgrade.completeGatedUpgrade(h.deps)).toEqual({ passed: true })
    expect(h.calls).toEqual(["gate", "commit", "pin", "prune", "log:GATE PASS"])
  })

  it("rolls back and confirms the predecessor on a failed gate, without committing, pinning or pruning", () => {
    const h = harness({ ok: false, detail: "chef-question failed" })
    expect(upgrade.completeGatedUpgrade(h.deps)).toEqual({ passed: false, rolledBackTo: "image:prev" })
    expect(h.calls).toEqual(["gate", "log:gate failed: chef-question failed", "rollback", "confirmRollback", "log:GATE FAIL — ROLLED BACK to image:prev"])
  })

  it("names a failed gate even when it gave no detail", () => {
    const h = harness({ ok: false })
    upgrade.completeGatedUpgrade(h.deps)
    expect(h.calls[1]).toBe("log:gate failed: see the case lines above")
  })

  it("lets a failed rollback or commit propagate, so nothing is pinned or reported as passed", () => {
    const rollbackFails = harness({ ok: false }, { rollback: true })
    expect(() => upgrade.completeGatedUpgrade(rollbackFails.deps)).toThrow("rollback broke")
    expect(rollbackFails.calls).not.toContain("confirmRollback")
    const commitFails = harness({ ok: true }, { commit: true })
    expect(() => upgrade.completeGatedUpgrade(commitFails.deps)).toThrow("commit broke")
    expect(commitFails.calls).toEqual(["gate", "commit"])
    const confirmFails = harness({ ok: false }, { confirmRollback: true })
    expect(() => upgrade.completeGatedUpgrade(confirmFails.deps)).toThrow("confirmRollback broke")
  })

  it("logs to the console by default", () => {
    const h = harness({ ok: true })
    const original = console.log
    const lines: string[] = []
    console.log = (line: string) => { lines.push(line) }
    try { upgrade.completeGatedUpgrade({ ...h.deps, log: undefined }) } finally { console.log = original }
    expect(lines).toEqual(["GATE PASS"])
  })
})

describe("heldUpgradeProblem", () => {
  it("is empty only while the journal exists and the new image is live", () => {
    expect(upgrade.heldUpgradeProblem({ journalExists: true, liveImage: "img:865", expectedImage: "img:865" })).toBeNull()
    expect(upgrade.heldUpgradeProblem({ journalExists: false, liveImage: "img:865", expectedImage: "img:865" })).toMatch(/journal is gone/)
    expect(upgrade.heldUpgradeProblem({ journalExists: true, liveImage: "img:864", expectedImage: "img:865" })).toMatch(/img:864.*img:865/)
  })
})

describe("runReplayGate", () => {
  const spawned: Array<{ file: string; args: string[]; options: Record<string, unknown> }> = []
  const spawn = (status: number | null, signal: string | null = null) => (file: string, args: string[], options: Record<string, unknown>) => { spawned.push({ file, args, options }); return { status, signal } }

  it("runs the live package's gate with an overall timeout and passes --plant through", () => {
    spawned.length = 0
    expect(upgrade.runReplayGate("chef-question", { spawn: spawn(0), exists: () => true })).toEqual({ ok: true })
    expect(spawned[0]!.args.slice(1)).toEqual(["run", "--plant", "chef-question"])
    expect(spawned[0]!.options).toMatchObject({ stdio: "inherit", timeout: upgrade.GATE_TIMEOUT_MS, killSignal: "SIGKILL" })
    expect(upgrade.GATE_TIMEOUT_MS).toBeGreaterThan(20 * 60 * 1000)
  })

  it("fails on a non-zero exit, a timeout kill, or a missing gate", () => {
    expect(upgrade.runReplayGate(undefined, { spawn: spawn(1), exists: () => true })).toMatchObject({ ok: false, detail: expect.stringContaining("exited 1") })
    expect(upgrade.runReplayGate(undefined, { spawn: spawn(null, "SIGKILL"), exists: () => true })).toMatchObject({ ok: false, detail: expect.stringContaining("SIGKILL") })
    expect(upgrade.runReplayGate(undefined, { spawn: spawn(0), exists: () => false })).toMatchObject({ ok: false, detail: expect.stringContaining("missing") })
  })
})

describe("parseUpgradeArgs", () => {
  it("accepts the documented forms", () => {
    expect(upgrade.parseUpgradeArgs(["upgrade", "0.1.0-alpha.865"])).toMatchObject({ phase: "upgrade", version: "0.1.0-alpha.865", noGate: false, plant: undefined, rehearse: undefined })
    expect(upgrade.parseUpgradeArgs(["upgrade", "0.1.0-alpha.865", "--plant", "chef-question"])).toMatchObject({ plant: "chef-question" })
    expect(upgrade.parseUpgradeArgs(["upgrade", "0.1.0-alpha.865", "--no-gate"])).toMatchObject({ noGate: true })
    expect(upgrade.parseUpgradeArgs(["upgrade", "0.1.0-alpha.865", "--rehearse", "start"])).toMatchObject({ rehearse: "start" })
    expect(upgrade.parseUpgradeArgs(["verify"])).toMatchObject({ phase: "verify", gate: false })
    expect(upgrade.parseUpgradeArgs(["verify", "--gate"])).toMatchObject({ phase: "verify", gate: true })
    expect(upgrade.parseUpgradeArgs(["preflight", "0.1.0-alpha.865"])).toMatchObject({ phase: "preflight", fresh: false })
    expect(upgrade.parseUpgradeArgs(["preflight", "0.1.0-alpha.865", "--fresh"])).toMatchObject({ phase: "preflight", fresh: true })
    expect(upgrade.parseUpgradeArgs(["prepare", "0.1.0-alpha.865", "--fresh", "--owner-id", "42"])).toMatchObject({ phase: "prepare", fresh: true, ownerId: "42" })
    expect(upgrade.parseUpgradeArgs(["prepare", "0.1.0-alpha.865"])).toMatchObject({ phase: "prepare", fresh: false, ownerId: undefined })
  })

  it.each([
    [[]], [["bogus"]], [["upgrade"]], [["upgrade", "latest"]], [["upgrade", "0.1.0-alpha.865", "--plant"]], [["upgrade", "0.1.0-alpha.865", "--wat"]],
    [["upgrade", "0.1.0-alpha.865", "extra"]], [["verify", "--no-gate"]], [["verify", "0.1.0-alpha.865"]], [["preflight", "0.1.0-alpha.865", "--no-gate"]],
    [["prepare", "0.1.0-alpha.865", "--fresh"]], [["prepare", "0.1.0-alpha.865", "--owner-id", "42"]], [["prepare", "0.1.0-alpha.865", "--fresh", "--owner-id", "0"]],
    [["prepare", "0.1.0-alpha.865", "--fresh", "--owner-id", "@ari"]], [["install", "0.1.0-alpha.865", "--fresh"]], [["upgrade", "0.1.0-alpha.865", "--fresh"]], [["preflight", "0.1.0-alpha.865", "--owner-id", "42"]],
    [["upgrade", "0.1.0-alpha.865", "--no-gate", "--plant", "x"]], [["upgrade", "0.1.0-alpha.865", "--rehearse", "start", "--no-gate"]], [["upgrade", "0.1.0-alpha.865", "--rehearse", "start", "--plant", "x"]],
  ])("rejects %j", (argv) => {
    expect(() => upgrade.parseUpgradeArgs(argv)).toThrow()
  })
})

describe("fresh install helpers", () => {
  const pins = { packageDigest: `sha256:${"a".repeat(64)}`, nodeDigest: `sha256:${"b".repeat(64)}` }
  it("builds a fresh request from the Telegram bot and the owner the installer named", () => {
    expect(upgrade.freshInstallRequest({ epochId: "e1", botId: "123", ownerId: "42", pins })).toEqual({
      schemaVersion: 1, epochId: "e1", botId: "123", ownerUserId: "42", ownerChatId: "42", ...pins, predecessorContract: "none",
    })
    expect(() => upgrade.freshInstallRequest({ epochId: "e1", botId: "0", ownerId: "42", pins })).toThrow(/bot id/u)
    expect(() => upgrade.freshInstallRequest({ epochId: "e1", botId: "123", ownerId: "-5", pins })).toThrow(/owner/u)
  })
  it("takes the bot id from getMe only when Telegram accepts the token and it belongs to that bot", () => {
    expect(upgrade.botIdFromGetMe({ ok: true, result: { id: 123 } }, "123:abc")).toBe("123")
    expect(() => upgrade.botIdFromGetMe({ ok: false }, "123:abc")).toThrow(/did not accept/u)
    expect(() => upgrade.botIdFromGetMe(null, "123:abc")).toThrow(/did not accept/u)
    expect(() => upgrade.botIdFromGetMe({ ok: true, result: { id: 999 } }, "123:abc")).toThrow(/does not belong/u)
  })
  it("carries a fresh install's contract into every later upgrade request, and only a fresh one", () => {
    const current = { schemaVersion: 1, epochId: "e1", botId: "123", ownerUserId: "42", ownerChatId: "42", packageDigest: "old", extra: "dropped" }
    expect(upgrade.upgradeRequest(current, pins)).toEqual({ schemaVersion: 1, epochId: "e1", botId: "123", ownerUserId: "42", ownerChatId: "42", ...pins })
    expect(upgrade.upgradeRequest({ ...current, predecessorContract: "none" }, pins)).toMatchObject({ predecessorContract: "none", ...pins })
  })
  it("treats a preserved file that was absent before as having nothing to preserve", () => {
    expect(upgrade.unchanged(null, null)).toBe(true)
    expect(upgrade.unchanged(null, "abc")).toBe(true)
    expect(upgrade.unchanged("abc", "abc")).toBe(true)
    expect(upgrade.unchanged("abc", null)).toBe(false)
    expect(upgrade.unchanged("abc", "def")).toBe(false)
  })
  it("rolls a failed fresh install back to nothing instead of restarting a predecessor", () => {
    const install = source.slice(source.indexOf("function install(version)"), source.indexOf("function killLeakedGateway"))
    expect(install.indexOf("if (fresh) {")).toBeLessThan(install.indexOf("autoRollback(rollbackImage, version)"))
    expect(install).toContain('"--rollback-image-id", rollbackImage ?? "none"')
    expect(source).toContain('"--operation", "seed"')
  })
})

describe("upgrade script contract", () => {
  const at = (needle: string | RegExp, from = 0) => {
    const found = typeof needle === "string" ? source.indexOf(needle, from) : source.slice(from).search(needle) + (source.slice(from).search(needle) < 0 ? 0 : from)
    expect(found, `${needle} must appear`).toBeGreaterThanOrEqual(0)
    return found
  }

  it("holds the commit, preserves, then gates, and only the gate or --no-gate path pins and prunes", () => {
    const body = source.slice(at("function upgrade(version, rehearse"), at("// ---- verify"))
    expect(body).toContain('rehearse ? ["--fail-after", rehearse] : gated ? ["--hold-commit"] : []')
    const order = [body.indexOf('"--hold-commit"'), body.indexOf("if (!gated || failure) resumeSupervision()\n  say(\"preservation\")"), body.indexOf("completeGatedUpgrade({")]
    expect(order.every((n) => n >= 0)).toBe(true)
    expect([...order].sort((a, b) => a - b)).toEqual(order)
    expect(body.match(/pinTemplate\(version\)/g)).toHaveLength(2)
    expect(body).toContain("} else if (!gated) { pinTemplate(version); pruneButlerImages() }")
    expect(body).toContain('"upgrade-rollback"')
    expect(body).toContain("pin: () => pinTemplate(version)")
    expect(body).toContain("--no-gate: this upgrade will NOT be replay-gated")
  })

  it("refuses a gated upgrade before touching anything when the replay peers are not provisioned", () => {
    const body = source.slice(at("function upgrade(version, rehearse"))
    expect(body.indexOf("replay peers are not provisioned")).toBeLessThan(body.indexOf("pauseSupervision()"))
  })

  it("looks for the provisioning record in the root-owned replay folder outside the bundle and says how to rotate (review of #1064, round 3, finding 1)", () => {
    expect(source).toContain('const GATE_PROVISION = "/mnt/user/appdata/ouro-butler/replay-client/provision.json"')
    expect(source).not.toContain("${BUNDLE}/state/replay-client")
    const hint = source.slice(at("replay peers are not provisioned"), at("replay peers are not provisioned") + 700)
    expect(hint).toContain("provision --rotate-replay-identities")
    expect(hint).toContain("ignored")
  })

  it("runs the live package's gate and passes --plant through", () => {
    expect(source).toContain("const GATE_SCRIPT = `${ROOT}/package/deploy/unraid/sanctuary-replay-gate.mjs`")
    expect(source).toContain('[GATE_SCRIPT, "run", ...(plant ? ["--plant", plant] : [])]')
    const body = source.slice(source.indexOf("function upgrade(version, rehearse"))
    // the held upgrade must still be the live one right before the gate may commit it, and again inside commit
    expect(body).toContain("const stillHeld = () => heldUpgradeProblem(")
    expect(body).toContain("expectedImage: image(version)")
    expect(body.slice(body.indexOf("runGate: () => {"), body.indexOf("commit: () => {"))).toContain("stillHeld()")
    expect(body.slice(body.indexOf("commit: () => {"), body.indexOf("rollback: () => {"))).toContain("stillHeld()")
  })

  it("no longer reaches into the bundle for grants: they live in the trust directory outside it", () => {
    const migrate = source.slice(source.indexOf("function migrateBundle("), source.indexOf("// Host supervision for the root-authority"))
    expect(migrate).not.toContain("restoreEscalationGrantRoot")
    expect(source).not.toContain("function restoreEscalationGrantRoot")
    // The legacy bundle file is only read, by the check that stops the upgrade dropping a holder; the upgrade never changes or copies it.
    expect(migrate).not.toContain("escalation-grants.json")
    expect(source.match(/state\/a2a\/escalation-grants\.json/g)).toHaveLength(3)
    expect(source).not.toMatch(/(chown|chmod|copyFile|rename)[^\n]*escalation-grants/)
  })
})

describe("the replay root restore", () => {
  it("refuses to restore state/replay when state itself, or the directory, resolves elsewhere, with a loud WARN", () => {
    const dir = (kind: string) => ({ isDirectory: () => kind === "dir", isSymbolicLink: () => kind === "link", isFile: () => kind === "file" })
    const harnessFor = (name: "replay", real: string | "throw", kind = "dir") => {
      const calls: string[] = []
      const logs: string[] = []
      const deps = {
        lstat: (p: string) => { if (p !== `/b/state/${name}`) throw new Error("ENOENT"); return dir(kind) },
        realpath: (p: string) => { if (real === "throw") throw new Error("ELOOP"); return p === "/b" ? "/real/b" : real },
        chmod: (p: string, m: number) => { calls.push(`chmod ${m.toString(8)} ${p}`) },
        rm: (p: string) => { calls.push(`rm ${p}`) },
        run: (_f: string, args: string[]) => { calls.push(args.join(" ")) },
        log: (l: string) => { logs.push(l) },
      }
      upgrade.restoreReplayRoot("/b", deps)
      return { calls, logs }
    }
    for (const name of ["replay"] as const) {
      // state is a link to somewhere else: the child's realpath is not the bundle's own
      const escaped = harnessFor(name, "/elsewhere/state/" + name)
      expect(escaped.calls).toEqual([])
      expect(escaped.logs).toEqual([expect.stringContaining("resolves outside the bundle's own state directory")])
      expect(harnessFor(name, "throw").calls).toEqual([])
      expect(harnessFor(name, "throw").logs).toHaveLength(1)
      expect(harnessFor(name, "x", "link").logs[0]).toContain("symlink")
    }
    // the legitimate replay directory is put back under root and its window file dropped
    const good = harnessFor("replay", "/real/b/state/replay")
    expect(good.calls).toEqual(["-h 0:0 /b/state/replay", "chmod 755 /b/state/replay", "rm /b/state/replay/window.json"])
    expect(good.logs).toEqual([])
    expect(harnessFor("replay", "/real/b/state/replay", "file").logs[0]).toContain("not a directory")
    expect(typeof upgrade.trustedStateChild).toBe("function")
    // defaults: a bundle that does not exist yields nothing and no WARN
    expect(upgrade.trustedStateChild("/definitely/not/here", "replay")).toBeNull()
  })
})

describe("host names the operator mapped in the template", () => {
  it("are applied by docker create, as Unraid applies them", () => {
    const xml = (params: string) => `<Container><ExtraParams>${params}</ExtraParams></Container>`
    expect(upgrade.templateAddHosts(xml("--restart=unless-stopped --user=10001:10001 --add-host=peer.tail.ts.net:100.64.0.1 --add-host other:100.64.0.2")))
      .toEqual(["--add-host", "peer.tail.ts.net:100.64.0.1", "--add-host", "other:100.64.0.2"])
    expect(upgrade.templateAddHosts(xml("--restart=unless-stopped"))).toEqual([])
    expect(upgrade.templateAddHosts("<Container/>")).toEqual([])
    expect(upgrade.templateAddHosts(null)).toEqual([])
    const recreate = source.slice(source.indexOf("function recreateResident("), source.indexOf("// Migrate the agent bundle"))
    expect(recreate).toContain('"--user", "10001:10001", ...addHosts,')
  })
})

describe("the operator trust directory", () => {
  const dest = "/etc/ouro/trust/sanctuary"
  it("is mounted read-only by docker create", () => {
    expect(upgrade.trustMount("sanctuary")).toBe("type=bind,src=/mnt/user/appdata/ouro-butler/trust/sanctuary,dst=/etc/ouro/trust/sanctuary,readonly")
    expect(upgrade.trustMount("butler")).toBe("type=bind,src=/mnt/user/appdata/ouro-butler/trust/sanctuary,dst=/etc/ouro/trust/butler,readonly")
    const recreate = source.slice(source.indexOf("function recreateResident("), source.indexOf("export function psycheProblems"))
    expect(recreate).toContain('"--mount", trustMount(name)')
    expect(recreate).toContain("const name = imageButlerName(image(version))")
    expect(recreate).toContain('"--mount", `type=bind,src=${hostBundle()},dst=${containerBundle(name)}`')
    expect(recreate.indexOf('"--mount", trustMount(name)')).toBeLessThan(recreate.indexOf("image(version)])"))
    expect(recreate.indexOf("ensureTrustHostDir()")).toBeLessThan(recreate.indexOf('docker(["create"'))
  })
  it("reports nothing for a read-only mount and names each problem otherwise", () => {
    expect(upgrade.trustMountIssue([{ Destination: dest, RW: false, Source: "/mnt/user/appdata/ouro-butler/trust/sanctuary" }])).toBeNull()
    expect(upgrade.trustMountIssue([{ Destination: dest, RW: true, Source: "/mnt/user/appdata/ouro-butler/trust/sanctuary" }])).toBe("the operator trust directory is mounted read-write in the resident")
    expect(upgrade.trustMountIssue([{ Destination: dest, RW: false, Source: "/elsewhere" }])).toBe("the operator trust directory is mounted from /elsewhere, not the root-owned host directory")
    const missing = "the operator trust directory is not mounted in the resident, so no grant would be honoured"
    const host = "/mnt/user/appdata/ouro-butler/trust/sanctuary"
    expect(upgrade.trustMountIssue([{ Destination: "/etc/ouro/trust/butler", RW: false, Source: host }], "butler")).toBeNull()
    expect(upgrade.trustMountIssue([{ Destination: dest, RW: false, Source: host }], "butler")).toBe(missing)
    expect(upgrade.trustMountIssue([])).toBe(missing)
    expect(upgrade.trustMountIssue(null)).toBe(missing)
    expect(upgrade.trustMountIssue([null])).toBe(missing)
  })
  it("is checked by verify", () => {
    const verifyBody = source.slice(source.indexOf("function verify("), source.indexOf("function fail("))
    expect(verifyBody).toContain("trustMountIssue(trustMount, name)")
    expect(verifyBody).toContain("const name = liveButlerName()")
  })
  it("accepts only a real root-owned directory closed to group and other writes", () => {
    expect(upgrade.trustDirIssue({ isDirectory: () => true, isSymbolicLink: () => false, uid: 0, mode: 0o40755 })).toBeNull()
    expect(upgrade.trustDirIssue({ isDirectory: () => true, isSymbolicLink: () => false, uid: 10001, mode: 0o40755 })).toContain("must be owned by root")
    expect(upgrade.trustDirIssue({ isDirectory: () => true, isSymbolicLink: () => false, uid: 0, mode: 0o40775 })).toContain("writable by group or other")
    expect(upgrade.trustDirIssue({ isDirectory: () => true, isSymbolicLink: () => true, uid: 0, mode: 0o40755 })).toContain("symlink")
    expect(upgrade.trustDirIssue({ isDirectory: () => false, isSymbolicLink: () => false, uid: 0, mode: 0o100644 })).toContain("not a directory")
  })
  it("warns about a friend whose record still carries the old delegationGrant and has no trusted grant", () => {
    const friends = { a: { name: "A", delegationGrant: { scope: "principal_commands" } }, b: { name: "B" }, c: { name: "C", delegationGrant: { scope: "principal_commands" } } }
    expect(upgrade.legacyDelegationGrantWarnings(friends, { c: {} })).toEqual([
      "A (a) has a delegationGrant on its friend record that is no longer honoured; grant it with `ouro a2a delegated-commands grant --friend a --did <did:key>` as root",
    ])
    expect(upgrade.legacyDelegationGrantWarnings({}, {})).toEqual([])
    expect(source.slice(source.indexOf("function preflight("), source.indexOf("function preflight(") + 9000)).toContain("legacyDelegationGrantWarnings(")
  })
})

describe("escalation holders the upgrade would drop", () => {
  it("names each legacy holder missing from the trusted file with the exact grant command", () => {
    const legacy = { claude: { did: "did:key:z6MkClaude" }, other: { did: "did:key:z6MkOther" }, odd: {} }
    const problems = upgrade.legacyEscalationGrantProblems(legacy, { other: {} })
    expect(problems).toHaveLength(2)
    expect(problems[0]).toContain("ouro a2a escalation grant --agent sanctuary --friend claude --did did:key:z6MkClaude")
    expect(problems[0]).toContain("/mnt/user/appdata/ouro-butler/trust/sanctuary/escalation-grants.json")
    expect(problems[1]).toContain("--friend odd --did <did:key>")
    expect(upgrade.legacyEscalationGrantProblems(legacy, { claude: {}, other: {}, odd: {} })).toEqual([])
    expect(upgrade.legacyEscalationGrantProblems(undefined, undefined)).toEqual([])
    expect(upgrade.legacyEscalationGrantProblems({ x: { did: "did:key:x" } }, undefined)).toHaveLength(1)
    expect(upgrade.legacyEscalationGrantProblems(legacy, { other: {} }, "butler")[0]).toContain("ouro a2a escalation grant --agent butler --friend claude")
  })

  it("fails preflight and verify on a dropped holder", () => {
    const preflight = source.slice(source.indexOf("function preflight("), source.indexOf("function preflight(") + 12000)
    expect(preflight).toMatch(/escalationGrantProblems\(name\)[\s\S]*dropped\.forEach\(\(line\) => bad\(line\)\)/)
    const verify = source.slice(source.indexOf("function verify("), source.indexOf("function verify(") + 4000)
    expect(verify).toMatch(/escalationGrantProblems\(name\)[\s\S]*droppedHolders\.forEach\(\(line\) => bad\(line\)\)/)
  })
})

describe("host supervision stays paused for the whole upgrade (the 945 rollback, 2026-10-25)", () => {
  const until = async (check: () => boolean, ms = 20_000) => {
    for (const end = Date.now() + ms; !check(); await new Promise((resolve) => setTimeout(resolve, 50))) if (Date.now() > end) throw new Error("timed out")
  }
  const mtime = (file: string) => fs.statSync(file).mtimeMs

  it("refreshes the maintenance flag while the upgrade lives, then drops the shutdown flag and stops once it is gone", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "supervision-hold-"))
    const flag = path.join(dir, "maintenance"), shutdownFlag = path.join(dir, "shutdown")
    fs.writeFileSync(flag, "x"); fs.writeFileSync(shutdownFlag, "x")
    const old = new Date(Date.now() - 20 * 60_000)
    fs.utimesSync(flag, old, old)
    const parent = spawn("/bin/sleep", ["30"], { stdio: "ignore" })
    const hold = upgrade.holdSupervision({ parentPid: parent.pid, flag, shutdownFlag, intervalSec: 0.2 })
    try {
      await until(() => mtime(flag) > Date.now() - 60_000)
      expect(fs.existsSync(shutdownFlag)).toBe(true)
      parent.kill("SIGKILL")
      await until(() => !fs.existsSync(shutdownFlag))
      await until(() => hold.exitCode !== null)
      fs.utimesSync(flag, old, old)
      await new Promise((resolve) => setTimeout(resolve, 500))
      // utimes stores seconds as a float, so the read-back can land a fraction of a millisecond away.
      expect(Math.round(mtime(flag))).toBe(old.getTime())
    } finally { parent.kill("SIGKILL"); hold.kill("SIGKILL") }
  })

  it("never recreates a flag that a resume has already released", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "supervision-hold-"))
    const flag = path.join(dir, "maintenance")
    const hold = upgrade.holdSupervision({ parentPid: process.pid, flag, shutdownFlag: path.join(dir, "shutdown"), intervalSec: 0.1 })
    try {
      await new Promise((resolve) => setTimeout(resolve, 500))
      expect(fs.existsSync(flag)).toBe(false)
    } finally { hold.kill("SIGKILL") }
  })

  it("runs the hold detached and unreferenced, so it neither blocks the upgrade's exit nor dies with its terminal", () => {
    const child = { unref: vi.fn() }
    const spawnImpl = vi.fn(() => child)
    expect(upgrade.holdSupervision({ spawnImpl })).toBe(child)
    expect(spawnImpl).toHaveBeenCalledWith("/bin/sh", ["-c", upgrade.SUPERVISION_HOLD_SH, "ouro-supervision-hold", String(process.pid), "/run/ouro-authority-maintenance", "/run/ouro-authority-shutdown", "60"], { detached: true, stdio: "ignore" })
    expect(child.unref).toHaveBeenCalled()
  })

  it("keeps the 30-minute expiry in both keeper scripts", () => {
    expect(source.match(/find \/run\/ouro-authority-maintenance -mmin -30/g)).toHaveLength(2)
  })

  it("starts the hold on pause and stops it before releasing the flag on resume", () => {
    const pause = source.slice(source.indexOf("function pauseSupervision()"), source.indexOf("function resumeSupervision()"))
    expect(pause).toContain("HOLD ??= holdSupervision()")
    expect(pause.indexOf("writeFileSync(MAINTENANCE")).toBeLessThan(pause.indexOf("HOLD ??= holdSupervision()"))
    const resume = source.slice(source.indexOf("function resumeSupervision()"), source.indexOf("// Keep Unraid's DockerMan template"))
    expect(resume.indexOf("process.kill(-HOLD.pid")).toBeGreaterThanOrEqual(0)
    expect(resume.indexOf("process.kill(-HOLD.pid")).toBeLessThan(resume.indexOf("rmSync(MAINTENANCE"))
  })

  it("does not resume before a held upgrade's gate, and refreshes the flag right before commit and rollback", () => {
    const body = source.slice(source.indexOf("async function upgrade(version, rehearse"), source.indexOf("// ---- verify"))
    const gateStart = body.indexOf("completeGatedUpgrade({")
    const beforeGate = body.slice(body.indexOf("pauseSupervision()"), gateStart)
    expect(beforeGate.match(/resumeSupervision\(\)/g)).toEqual(["resumeSupervision()"])
    expect(beforeGate).toContain("if (!gated || failure) resumeSupervision()")
    for (const [from, to] of [["commit: () => {", "rollback: () => {"], ["rollback: () => {", "confirmRollback: () => {"]]) {
      const step = body.slice(body.indexOf(from), body.indexOf(to))
      expect(step.trimStart().split("\n")[1]!.trim()).toBe("pauseSupervision()")
      expect(step).toContain("resumeSupervision()")
    }
  })

  it("leaves supervision paused after a failed rollback, so the keeper's boot does not race a manual retry", () => {
    const body = source.slice(source.indexOf("async function upgrade(version, rehearse"), source.indexOf("// ---- verify"))
    for (const failure of body.split("fail(ROLLBACK_FAILED(e, lifecycle))").slice(0, -1)) expect(failure.slice(-200)).not.toContain("resumeSupervision()")
    expect(body.match(/fail\(ROLLBACK_FAILED\(e, lifecycle\)\)/g)).toHaveLength(2)
    expect(body.slice(body.indexOf("rollback: () => {"), body.indexOf("confirmRollback: () => {"))).not.toContain("finally")
    expect(source).toContain("touch ${MAINTENANCE}; node ${lifecycle} upgrade-rollback")
  })
})

describe("the upgrade script wiring", () => {
  it("does nothing when imported, and the gate it calls ships in the same directory", () => {
    expect(source).toContain("if (process.argv[1] && fileURLToPath(import.meta.url) === realpathSync(process.argv[1])) run(process.argv.slice(2)).catch(")
    expect(fs.existsSync(path.join(path.dirname(SCRIPT), "sanctuary-replay-gate.mjs"))).toBe(true)
  })
})

describe("telegramApiReachable", () => {
  const sleeps: number[] = []
  const sleep = async (ms: number) => { sleeps.push(ms) }
  it("is reachable on any HTTP answer, probing the bare API host without a token", async () => {
    sleeps.length = 0
    const fetchImpl = vi.fn(async () => new Response("", { status: 404 }))
    await expect(upgrade.telegramApiReachable({ fetchImpl, sleep })).resolves.toEqual({ ok: true, detail: "HTTP 404" })
    expect(fetchImpl).toHaveBeenCalledOnce()
    expect(fetchImpl.mock.calls[0]![0]).toBe("https://api.telegram.org/")
    expect(fetchImpl.mock.calls[0]![1]).toMatchObject({ method: "GET" })
    expect(sleeps).toEqual([])
  })
  it("retries a transient failure and then succeeds", async () => {
    sleeps.length = 0
    const fetchImpl = vi.fn()
      .mockRejectedValueOnce(new TypeError("fetch failed", { cause: new Error("getaddrinfo EAI_AGAIN api.telegram.org") }))
      .mockResolvedValueOnce(new Response("", { status: 302 }))
    await expect(upgrade.telegramApiReachable({ fetchImpl, sleep, retryDelayMs: 7 })).resolves.toEqual({ ok: true, detail: "HTTP 302" })
    expect(sleeps).toEqual([7])
  })
  it("reports unreachable after every try, with the underlying cause", async () => {
    sleeps.length = 0
    const fetchImpl = vi.fn(async () => { throw new TypeError("fetch failed", { cause: new Error("getaddrinfo EAI_AGAIN api.telegram.org") }) })
    const result = await upgrade.telegramApiReachable({ fetchImpl, sleep, tries: 3, retryDelayMs: 5 })
    expect(result).toEqual({ ok: false, detail: "fetch failed: getaddrinfo EAI_AGAIN api.telegram.org (3 attempts)" })
    expect(fetchImpl).toHaveBeenCalledTimes(3)
    expect(sleeps).toEqual([5, 5])
  })
  it("describes non-Error and cause-less failures, and never claims reachability with zero tries", async () => {
    const strings = await upgrade.telegramApiReachable({ fetchImpl: async () => { throw "boom" }, sleep, tries: 1 })
    expect(strings).toEqual({ ok: false, detail: "boom (1 attempts)" })
    const plain = await upgrade.telegramApiReachable({ fetchImpl: async () => { throw new Error("timed out") }, sleep, tries: 1 })
    expect(plain.detail).toBe("timed out (1 attempts)")
    expect((await upgrade.telegramApiReachable({ tries: 0 })).ok).toBe(false)
  })
  it("uses the real timer and fetch by default", async () => {
    const real = globalThis.fetch
    globalThis.fetch = vi.fn().mockRejectedValueOnce(new Error("down")).mockResolvedValueOnce(new Response("", { status: 200 })) as never
    try { await expect(upgrade.telegramApiReachable({ retryDelayMs: 1 })).resolves.toMatchObject({ ok: true }) } finally { globalThis.fetch = real }
  })
  it("is checked in the upgrade before host supervision is paused", () => {
    const body = source.slice(source.indexOf("async function upgrade(version, rehearse"))
    const check = body.indexOf("await checkTelegramBeforePause(")
    expect(check).toBeGreaterThan(0)
    expect(check).toBeLessThan(body.indexOf("pauseSupervision()"))
    expect(body.slice(check, body.indexOf("pauseSupervision()"))).toContain("Nothing was paused or changed")
  })
})

describe("checkTelegramBeforePause", () => {
  it("probes Telegram on a fresh upgrade", async () => {
    const probe = vi.fn(async () => ({ ok: true, detail: "HTTP 200" }))
    await expect(upgrade.checkTelegramBeforePause({ journalExists: false, probe })).resolves.toEqual({ skipped: false, ok: true, detail: "HTTP 200" })
    expect(probe).toHaveBeenCalledOnce()
  })
  it("passes a failed probe through", async () => {
    const probe = async () => ({ ok: false, detail: "down (3 attempts)" })
    await expect(upgrade.checkTelegramBeforePause({ journalExists: false, probe })).resolves.toEqual({ skipped: false, ok: false, detail: "down (3 attempts)" })
  })
  it("skips the probe when an upgrade journal exists, so a resume or rollback is never blocked by it", async () => {
    const probe = vi.fn()
    await expect(upgrade.checkTelegramBeforePause({ journalExists: true, probe })).resolves.toEqual({ skipped: true, ok: true, detail: "upgrade journal present" })
    expect(probe).not.toHaveBeenCalled()
  })
  it("defaults to the real probe", async () => {
    const real = globalThis.fetch
    globalThis.fetch = vi.fn().mockResolvedValue(new Response("", { status: 200 })) as never
    try { await expect(upgrade.checkTelegramBeforePause({ journalExists: false })).resolves.toMatchObject({ skipped: false, ok: true }) } finally { globalThis.fetch = real }
  })
  it("is what the upgrade calls before pausing, keyed on the upgrade journal", () => {
    const body = source.slice(source.indexOf("async function upgrade(version, rehearse"))
    const check = body.indexOf("await checkTelegramBeforePause({ journalExists: existsSync(UPGRADE_JOURNAL)")
    expect(check).toBeGreaterThan(0)
    expect(check).toBeLessThan(body.indexOf("pauseSupervision()"))
  })
})

describe("the psyche folder is resident-owned and writable", () => {
  const node = (uid: number, mode: number, kind: "dir" | "file" | "link", children: Record<string, ReturnType<typeof node>> = {}) => ({ uid, mode, kind, children })
  const fsFor = (tree: ReturnType<typeof node>) => {
    const find = (p: string) => p.split("/").filter(Boolean).slice(1).reduce((cur, part) => cur.children[part]!, tree)
    return {
      lstat: (p: string) => { const n = find(p); return { uid: n.uid, mode: n.mode, isSymbolicLink: () => n.kind === "link", isDirectory: () => n.kind === "dir" } },
      readdir: (p: string) => Object.keys(find(p).children),
    }
  }
  const sound = () => node(10001, 0o755, "dir", { "SOUL.md": node(10001, 0o600, "file"), sub: node(10001, 0o755, "dir", { "LORE.md": node(10001, 0o600, "file") }) })

  it("finds nothing wrong with a resident-owned 0755/0600 tree", () => {
    expect(upgrade.psycheProblems("/p", fsFor(sound()))).toEqual([])
  })
  it("accepts a resident-owned 0644 file, which the Butler may create", () => {
    const tree = sound()
    tree.children["TACIT.md"] = node(10001, 0o644, "file")
    expect(upgrade.psycheProblems("/p", fsFor(tree))).toEqual([])
  })
  it("reports a root-owned file, a group-writable file, a group-writable directory and a symlink", () => {
    const tree = sound()
    tree.children["SOUL.md"] = node(0, 0o644, "file")
    tree.children["LORE.md"] = node(10001, 0o664, "file")
    tree.children.sub!.mode = 0o775
    tree.children.link = node(10001, 0o777, "link")
    const problems = upgrade.psycheProblems("/p", fsFor(tree))
    expect(problems).toEqual(expect.arrayContaining(["/p/SOUL.md is owned by uid 0, not the resident (10001)", "/p/LORE.md is writable by group or others (mode 664)", "/p/sub is writable by group or others (mode 775)", "/p/link is a symlink"]))
    expect(problems).toHaveLength(4)
  })
  it("uses the real filesystem by default", () => {
    const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "psyche-own-"))
    fs.writeFileSync(path.join(dir, "a.md"), "x")
    fs.chmodSync(path.join(dir, "a.md"), 0o666)
    expect(upgrade.psycheProblems(dir).some((line: string) => line.includes("a.md is writable by group or others (mode 666)"))).toBe(true)
    fs.rmSync(dir, { recursive: true, force: true })
  })
  it("is restored after the bundle is handed back to the resident, and checked by verify", () => {
    const migrate = source.slice(source.indexOf("function migrateBundle("), source.indexOf("// Host supervision for the root-authority gateway"))
    expect(migrate.indexOf('"-R", "10001:10001", BUNDLE')).toBeLessThan(migrate.indexOf("restorePsycheRoot()"))
    expect(source).not.toContain('"-R", "-h", "0:0", dir')
    const verifyBody = source.slice(source.indexOf("function verify("), source.indexOf("function fail("))
    expect(verifyBody).toContain("psycheProblems(psycheDir)")
    expect(verifyBody).toContain('ok("psyche files are resident-owned and writable")')
    expect(verifyBody).toContain("bad(`psyche files must be owned by the resident (uid 10001), not writable by group or others, and not symlinks: ")
    expect(verifyBody).not.toContain("do not match what the resident boot check requires")
  })
  it("restorePsycheModes sets directories 0755 and files 0600 and leaves symlinks alone", () => {
    const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "psyche-modes-"))
    fs.mkdirSync(path.join(dir, "sub"))
    fs.writeFileSync(path.join(dir, "sub", "a.md"), "x"); fs.chmodSync(path.join(dir, "sub", "a.md"), 0o644)
    fs.chmodSync(path.join(dir, "sub"), 0o700)
    fs.symlinkSync("sub/a.md", path.join(dir, "link"))
    upgrade.restorePsycheModes(dir)
    expect(fs.statSync(path.join(dir, "sub")).mode & 0o777).toBe(0o755)
    expect(fs.statSync(path.join(dir, "sub", "a.md")).mode & 0o777).toBe(0o600)
    fs.rmSync(dir, { recursive: true, force: true })
  })
})

describe("the resident's psyche mount", () => {
  const dest = "/home/ouro/AgentBundles/sanctuary.ouro/psyche"
  it("is no longer passed to docker create", () => {
    expect(upgrade.PSYCHE_MOUNT).toBeUndefined()
    const recreate = source.slice(source.indexOf("function recreateResident("), source.indexOf("// Migrate the agent bundle"))
    expect(recreate).toContain('docker(["create"')
    expect(recreate).not.toContain("psyche")
  })
  it("accepts the old shape: a separate read-only psyche mount", () => {
    expect(upgrade.psycheMountIssue([{ Destination: dest, RW: false }, { Destination: "/other", RW: true }])).toBeNull()
  })
  it("accepts the new shape: no separate psyche mount, including for malformed input", () => {
    expect(upgrade.psycheMountIssue([{ Destination: "/other", RW: false }])).toBeNull()
    expect(upgrade.psycheMountIssue([])).toBeNull()
    expect(upgrade.psycheMountIssue(null)).toBeNull()
    expect(upgrade.psycheMountIssue([null, undefined])).toBeNull()
  })
  it("reports a separate read-write psyche mount", () => {
    expect(upgrade.psycheMountIssue([{ Destination: dest, RW: true }])).toBe("psyche is mounted read-write as a separate mount in the resident")
    expect(upgrade.psycheMountIssue([{ Destination: "/home/ouro/AgentBundles/butler.ouro/psyche", RW: true }], "butler")).toBe("psyche is mounted read-write as a separate mount in the resident")
    expect(upgrade.psycheMountIssue([{ Destination: "/home/ouro/AgentBundles/butler.ouro/psyche", RW: false }], "butler")).toBeNull()
  })
  it("is checked by verify", () => {
    const verifyBody = source.slice(source.indexOf("function verify("), source.indexOf("function fail("))
    expect(verifyBody).toContain("psycheMountIssue(psycheMount, name)")
    expect(verifyBody).toContain('ok("psyche mount is in a supported shape")')
    expect(verifyBody).toContain('"psyche files are resident-owned and writable"')
    expect(verifyBody).not.toContain("resident-owned 0600")
  })
  it("has verify report whether the installed DockerMan template still carries the psyche Config", () => {
    const verifyBody = source.slice(source.indexOf("function verify("), source.indexOf("function fail("))
    const check = verifyBody.slice(verifyBody.indexOf("existsSync(TEMPLATE)"))
    expect(check).toMatch(/^existsSync\(TEMPLATE\) && BUTLER_NAMES\.some\(\(butler\) => readFileSync\(TEMPLATE, "utf8"\)\.includes\(`Target="\$\{psycheTarget\(butler\)\}"`\)\)/u)
    expect(check).toContain('? bad("installed DockerMan template still mounts the psyche read-only; a DockerMan Apply would restore it")')
    expect(check).toContain(': ok("installed DockerMan template has no separate psyche mount")')
  })
})

describe("the installed DockerMan template loses its psyche Config", () => {
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const { parseDockerManTemplateXml } = require("../../../deploy/unraid/docker-man-template-xml.cjs")
  const psycheLine = '  <Config Name="Psyche (read-only)" Target="/home/ouro/AgentBundles/sanctuary.ouro/psyche" Default="/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro/psyche" Mode="ro" Description="psyche" Type="Path" Display="always" Required="true" Mask="false">/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro/psyche</Config>\n'
  const installed = (psyche: boolean) => [
    '<?xml version="1.0"?>\n',
    '<Container version="2">\n',
    "  <Name>ouro-butler</Name>\n",
    "  <Repository>ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.978</Repository>\n",
    '  <Config Name="Bundle" Target="/home/ouro/AgentBundles/sanctuary.ouro" Default="/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro" Mode="rw" Type="Path">/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro</Config>\n',
    '  <Config Name="Authority socket" Target="/run/ouro-authority" Mode="ro" Type="Path">/run/ouro-authority</Config>\n',
    psyche ? psycheLine : "",
    '  <Config Name="Trust" Target="/etc/ouro/trust/sanctuary" Mode="ro" Type="Path">/mnt/user/appdata/ouro-butler/trust/sanctuary</Config>\n',
    "</Container>\n",
  ].join("")
  it("removes the psyche Config and leaves every other byte unchanged", () => {
    const before = installed(true)
    expect(parseDockerManTemplateXml(before)).not.toBeNull()
    const after = upgrade.withoutPsycheConfig(before, parseDockerManTemplateXml)
    expect(after).toBe(installed(false))
    expect(after).toBe(before.replace(psycheLine, ""))
  })
  it("leaves a template without the psyche Config unchanged", () => {
    expect(upgrade.withoutPsycheConfig(installed(false), parseDockerManTemplateXml)).toBe(installed(false))
  })
  it("leaves a template the parser cannot read unchanged", () => {
    const broken = installed(true).replace("</Container>\n", "")
    expect(upgrade.withoutPsycheConfig(broken, parseDockerManTemplateXml)).toBe(broken)
  })
  it("removes a psyche Config under the Butler's new name too", () => {
    const renamed = installed(true).replaceAll("/home/ouro/AgentBundles/sanctuary.ouro", "/home/ouro/AgentBundles/butler.ouro")
    expect(upgrade.withoutPsycheConfig(renamed, parseDockerManTemplateXml)).toBe(installed(false).replaceAll("/home/ouro/AgentBundles/sanctuary.ouro", "/home/ouro/AgentBundles/butler.ouro"))
  })
  it("leaves a Config hidden in a comment unchanged", () => {
    const commented = installed(false).replace("</Container>", `<!-- ${psycheLine.trim()} -->\n</Container>`)
    expect(upgrade.withoutPsycheConfig(commented, parseDockerManTemplateXml)).toBe(commented)
  })
  it("is applied by pinTemplate with the installed package's parser", () => {
    const pin = source.slice(source.indexOf("function pinTemplate("), source.indexOf("// Every release pulls"))
    expect(pin).toContain("withoutPsycheConfig(")
    expect(pin).toContain("${ROOT}/package/deploy/unraid/docker-man-template-xml.cjs")
  })
})

describe("the psyche survives every ship and rollback", () => {
  const owner = { uid: process.getuid!(), gid: process.getgid!() }
  const files = ["SOUL.md", "IDENTITY.md", "LORE.md", "ASPIRATIONS.md", "TACIT.md"]
  let parseCases: (text: string) => { cases: Array<{ id: string; status: string; checks: Array<{ name: string; ok: boolean; detail?: string }> }> }
  beforeAll(async () => {
    ({ parseCases } = await import(/* @vite-ignore */ path.resolve(__dirname, "../../../scripts/butler-ship-lib.mjs")))
  })
  const psyche = () => {
    const dir = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "psyche-marker-")), "psyche")
    fs.mkdirSync(dir)
    for (const name of files) fs.writeFileSync(path.join(dir, name), `${name} as the house wrote it\n`)
    return dir
  }
  const marker = (dir: string) => path.join(dir, ".release-marker")
  const aside = (file: string) => fs.renameSync(file, path.join(fs.mkdtempSync(path.join(os.tmpdir(), "psyche-aside-")), path.basename(file)))
  // Stands in for /proc/self/fd/<dirfd>/<name> on any OS: it follows the directory the descriptor holds, wherever it moves.
  // `swapOn` renames psyche/ away and puts a symlink to an outside folder in its place the first time a name starting with it is reached.
  const anchored = (dir: string, swapOn?: string, { gap = false } = {}) => {
    let home = dir
    const outside = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-outside-"))
    return {
      outside,
      home: () => home,
      at: (_fd: number, name: string) => {
        if (swapOn !== undefined && name.startsWith(swapOn) && home === dir) {
          home = `${dir}.moved`
          fs.renameSync(dir, home)
          if (!gap) fs.symlinkSync(outside, dir)
        }
        return path.join(home, name)
      },
    }
  }
  const plant = (dir: string) => upgrade.plantPsycheMarker(dir, owner, { at: anchored(dir).at })

  it("addresses every file through the held directory descriptor on the Linux host", () => {
    expect(upgrade.psycheFdPath(7, "SOUL.md")).toBe("/proc/self/fd/7/SOUL.md")
  })
  it.runIf(process.platform === "linux")("plants, checks and removes through /proc/self/fd by default", () => {
    const dir = psyche()
    const planted = upgrade.plantPsycheMarker(dir, owner)
    expect(upgrade.psycheSurvival(dir, planted)).toBeNull()
    expect(upgrade.removePsycheMarker(dir, planted.token)).toBeNull()
    expect(fs.existsSync(marker(dir))).toBe(false)
  })
  it("plants a private, resident-owned marker and hashes the four identity files", () => {
    const dir = psyche()
    const planted = plant(dir)
    expect(planted.token).toMatch(/^[0-9a-f]{32}$/)
    expect(fs.readFileSync(marker(dir), "utf8")).toBe(planted.token)
    const stat = fs.lstatSync(marker(dir))
    expect(stat.mode & 0o777).toBe(0o600)
    expect([stat.uid, stat.gid]).toEqual([owner.uid, owner.gid])
    expect(Object.keys(planted.identity).sort()).toEqual(["ASPIRATIONS.md", "IDENTITY.md", "LORE.md", "SOUL.md"])
    expect(planted.identity["SOUL.md"]).toBe(require("node:crypto").createHash("sha256").update("SOUL.md as the house wrote it\n").digest("hex"))
    expect(fs.readdirSync(dir).sort()).toEqual([".release-marker", ...files].sort())
  })
  it("replaces a stale marker, even a symlink, without following it", () => {
    const dir = psyche()
    const outside = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "psyche-outside-")), "target")
    fs.writeFileSync(outside, "untouched")
    fs.symlinkSync(outside, marker(dir))
    const planted = plant(dir)
    expect(fs.readFileSync(outside, "utf8")).toBe("untouched")
    expect(fs.lstatSync(marker(dir)).isSymbolicLink()).toBe(false)
    expect(fs.readFileSync(marker(dir), "utf8")).toBe(planted.token)
  })
  it("refuses, before anything is written, a psyche that is a symlink or lacks an identity file or a regular TACIT", () => {
    const dir = psyche()
    const link = `${dir}-link`
    fs.symlinkSync(dir, link)
    expect(() => upgrade.plantPsycheMarker(link, owner, { at: anchored(link).at })).toThrow(`${link} is not a real directory`)
    expect(() => upgrade.plantPsycheMarker(`${dir}-absent`, owner, { at: anchored(dir).at })).toThrow(`${dir}-absent is not a real directory`)
    aside(path.join(dir, "LORE.md"))
    expect(() => plant(dir)).toThrow("psyche/LORE.md is missing")
    const noTacit = psyche()
    aside(path.join(noTacit, "TACIT.md"))
    expect(() => plant(noTacit)).toThrow("psyche/TACIT.md is missing")
    const tacitLink = psyche()
    aside(path.join(tacitLink, "TACIT.md"))
    fs.symlinkSync(path.join(tacitLink, "SOUL.md"), path.join(tacitLink, "TACIT.md"))
    expect(() => plant(tacitLink)).toThrow("psyche/TACIT.md is a symlink")
    for (const refused of [dir, noTacit, tacitLink]) expect(fs.readdirSync(refused).filter((name) => name.startsWith(".release-marker"))).toEqual([])
  })
  it("refuses to write when psyche/ is swapped for a symlink between the open and the write, touching nothing outside", () => {
    const dir = psyche()
    const swap = anchored(dir, "TACIT.md")
    expect(() => upgrade.plantPsycheMarker(dir, owner, { at: swap.at })).toThrow(`${dir} was replaced while root was working in it; refusing`)
    expect(fs.readdirSync(swap.outside)).toEqual([])
    expect(fs.readdirSync(swap.home()).sort()).toEqual([...files].sort())
  })
  it("refuses to write when psyche/ is moved away and nothing takes its place", () => {
    const dir = psyche()
    const swap = anchored(dir, "TACIT.md", { gap: true })
    expect(() => upgrade.plantPsycheMarker(dir, owner, { at: swap.at })).toThrow(`${dir} was replaced while root was working in it; refusing`)
    expect(fs.existsSync(dir)).toBe(false)
    expect(fs.readdirSync(swap.home()).sort()).toEqual([...files].sort())
  })
  it("refuses to rename when psyche/ is swapped after the marker was staged, and clears the stage", () => {
    const dir = psyche()
    const swap = anchored(dir, ".release-marker.")
    expect(() => upgrade.plantPsycheMarker(dir, owner, { at: swap.at })).toThrow(`${dir} was replaced while root was working in it; refusing`)
    expect(fs.readdirSync(swap.outside)).toEqual([])
    expect(fs.readdirSync(swap.home()).sort()).toEqual([...files].sort())
  })
  it("gives null after a plant, and still null when only TACIT changed", () => {
    const dir = psyche()
    const planted = plant(dir)
    const { at } = anchored(dir)
    expect(upgrade.psycheSurvival(dir, planted, { at })).toBeNull()
    fs.writeFileSync(path.join(dir, "TACIT.md"), "I learned the house wants English subtitles.\n")
    expect(upgrade.psycheSurvival(dir, planted, { at })).toBeNull()
  })
  it("names a changed identity file, a missing file, a deleted marker, a foreign token and a missing psyche", () => {
    const survival = (dir: string, planted: unknown) => upgrade.psycheSurvival(dir, planted, { at: anchored(dir).at })
    const changed = psyche()
    const plantedChanged = plant(changed)
    fs.writeFileSync(path.join(changed, "SOUL.md"), "someone else's soul\n")
    expect(survival(changed, plantedChanged)).toBe("psyche/SOUL.md changed")
    const missing = psyche()
    const plantedMissing = plant(missing)
    aside(path.join(missing, "TACIT.md"))
    expect(survival(missing, plantedMissing)).toBe("psyche/TACIT.md is missing")
    const gone = psyche()
    const plantedGone = plant(gone)
    aside(marker(gone))
    expect(survival(gone, plantedGone)).toBe("psyche/.release-marker is missing")
    const foreign = psyche()
    const plantedForeign = plant(foreign)
    fs.writeFileSync(marker(foreign), "another upgrade's token")
    expect(survival(foreign, plantedForeign)).toBe("psyche/.release-marker does not hold this upgrade's token")
    const swapped = psyche()
    const plantedSwapped = plant(swapped)
    aside(swapped)
    expect(survival(swapped, plantedSwapped)).toBe(`${swapped} is not a real directory`)
  })
  it("names a FIFO, a symlink and an oversized file without hanging or following them", () => {
    const survival = (dir: string, planted: unknown) => upgrade.psycheSurvival(dir, planted, { at: anchored(dir).at })
    const fifo = psyche()
    const plantedFifo = plant(fifo)
    aside(path.join(fifo, "IDENTITY.md"))
    require("node:child_process").execFileSync("mkfifo", [path.join(fifo, "IDENTITY.md")])
    expect(survival(fifo, plantedFifo)).toBe("psyche/IDENTITY.md is not a regular file")
    const link = psyche()
    const plantedLink = plant(link)
    const secret = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "psyche-outside-")), "secret")
    fs.writeFileSync(secret, plantedLink.token)
    aside(marker(link))
    fs.symlinkSync(secret, marker(link))
    expect(survival(link, plantedLink)).toBe("psyche/.release-marker is a symlink")
    const big = psyche()
    const plantedBig = plant(big)
    fs.writeFileSync(path.join(big, "LORE.md"), Buffer.alloc(1024 * 1024 + 1, 0x61))
    expect(survival(big, plantedBig)).toBe("psyche/LORE.md is larger than 1 MiB")
    const unreadable = psyche()
    const plantedUnreadable = plant(unreadable)
    expect(upgrade.psycheSurvival(unreadable, plantedUnreadable, { at: () => "\0" })).toMatch(/^psyche\/\.release-marker could not be opened \(/)
  })
  it("caps a read at its limit even when the file grew after its size was checked", () => {
    const dir = psyche()
    const read = (limit: number) => {
      const fd = fs.openSync(path.join(dir, "SOUL.md"), "r")
      try { return upgrade.readPsycheBytes(fd, limit) } finally { fs.closeSync(fd) }
    }
    expect(read(4)).toEqual({ problem: "is larger than 1 MiB" })
    expect(read(1024)).toEqual({ bytes: Buffer.from("SOUL.md as the house wrote it\n") })
  })
  it("removes only a marker that holds the token, and tolerates one that is gone", () => {
    const dir = psyche()
    const planted = plant(dir)
    const { at } = anchored(dir)
    fs.writeFileSync(marker(dir), "another upgrade's token")
    expect(upgrade.removePsycheMarker(dir, planted.token, { at })).toBe("psyche/.release-marker does not hold this upgrade's token")
    expect(fs.readFileSync(marker(dir), "utf8")).toBe("another upgrade's token")
    fs.writeFileSync(marker(dir), planted.token)
    expect(upgrade.removePsycheMarker(dir, planted.token, { at })).toBeNull()
    expect(fs.existsSync(marker(dir))).toBe(false)
    expect(upgrade.removePsycheMarker(dir, planted.token, { at })).toBe("psyche/.release-marker is missing")
    expect(upgrade.removePsycheMarker(`${dir}-absent`, planted.token, { at })).toBe(`${dir}-absent is not a real directory`)
    expect(fs.readdirSync(dir).sort()).toEqual([...files].sort())
  })
  it("refuses to unlink when psyche/ is swapped between the read and the unlink, touching nothing outside", () => {
    const dir = psyche()
    const planted = plant(dir)
    const swap = anchored(dir, ".release-marker")
    fs.writeFileSync(path.join(swap.outside, ".release-marker"), planted.token)
    expect(upgrade.removePsycheMarker(dir, planted.token, { at: swap.at })).toBe(`${dir} was replaced while root was working in it; refusing`)
    expect(fs.readFileSync(path.join(swap.outside, ".release-marker"), "utf8")).toBe(planted.token)
    expect(fs.readFileSync(path.join(swap.home(), ".release-marker"), "utf8")).toBe(planted.token)
  })
  it("prints a case line butler-ship's parseCases reports, pass or fail", () => {
    const dir = psyche()
    const planted = plant(dir)
    const { at } = anchored(dir)
    const lines: string[] = []
    expect(upgrade.reportPsycheSurvival("psyche-survives-rollback", dir, planted, (line: string) => lines.push(line), { at })).toBeNull()
    fs.writeFileSync(path.join(dir, "IDENTITY.md"), "changed\n")
    expect(upgrade.reportPsycheSurvival("psyche-survives-rollback", dir, planted, (line: string) => lines.push(line), { at })).toBe("psyche/IDENTITY.md changed")
    expect(lines.every((line) => line.startsWith('{"id":"psyche-survives-rollback","status":'))).toBe(true)
    const name = "the psyche marker and all five psyche files survived, with the four identity files byte-identical"
    expect(parseCases(lines.join("\n")).cases).toEqual([
      { id: "psyche-survives-rollback", status: "pass", checks: [{ name, ok: true }] },
      { id: "psyche-survives-rollback", status: "fail", checks: [{ name, ok: false, detail: "psyche/IDENTITY.md changed" }] },
    ])
    const original = console.log
    const printed: string[] = []
    console.log = (line: string) => { printed.push(line) }
    try { upgrade.reportPsycheSurvival("psyche-survives-release", `${dir}-absent`, planted) } finally { console.log = original }
    expect(parseCases(printed.join("\n")).cases[0]).toMatchObject({ id: "psyche-survives-release", status: "fail" })
  })
  it("has completeGatedUpgrade roll back and print the psyche-survives-release fail line when the psyche did not survive", () => {
    const dir = psyche()
    const planted = plant(dir)
    const { at } = anchored(dir)
    fs.writeFileSync(path.join(dir, "SOUL.md"), "rewritten by a release\n")
    const h = harness({ ok: true })
    const lines: string[] = []
    const log = (line: string) => { lines.push(line); h.deps.log(line) }
    const outcome = upgrade.completeGatedUpgrade({
      ...h.deps,
      log,
      runGate: () => {
        const problem = upgrade.reportPsycheSurvival("psyche-survives-release", dir, planted, log, { at })
        return problem ? { ok: false, detail: problem } : h.deps.runGate()
      },
    })
    expect(outcome).toEqual({ passed: false, rolledBackTo: "image:prev" })
    expect(h.calls).not.toContain("gate")
    expect(h.calls).not.toContain("commit")
    expect(h.calls).toEqual(expect.arrayContaining(["rollback", "confirmRollback", "log:gate failed: psyche/SOUL.md changed"]))
    expect(parseCases(lines.join("\n")).cases).toEqual([expect.objectContaining({ id: "psyche-survives-release", status: "fail" })])
  })
  it("plants only on a gated upgrade, before the pause, checks it in runGate and confirmRollback, and removes it in a finally", () => {
    const body = source.slice(source.indexOf("async function upgrade(version, rehearse"), source.indexOf("// ---- verify"))
    const plantAt = body.indexOf("plantPsycheMarker(psycheDir(), { uid: 10001, gid: 10001 })")
    expect(plantAt).toBeGreaterThan(0)
    expect(body.slice(0, plantAt)).toContain("if (gated) {")
    expect(plantAt).toBeLessThan(body.indexOf("pauseSupervision()"))
    const runGate = body.slice(body.indexOf("runGate: () => {"), body.indexOf("commit: () => {"))
    expect(runGate.indexOf('reportPsycheSurvival("psyche-survives-release", psycheDir(), planted)')).toBeGreaterThan(runGate.indexOf("waitForButler(image(version), 300)"))
    expect(runGate.indexOf('reportPsycheSurvival("psyche-survives-release", psycheDir(), planted)')).toBeLessThan(runGate.indexOf("runReplayGate(plant)"))
    const confirm = body.slice(body.indexOf("confirmRollback: () => {"), body.indexOf("pin: () => pinTemplate(version)"))
    expect(confirm.indexOf('reportPsycheSurvival("psyche-survives-rollback", psycheDir(), planted)')).toBeGreaterThan(confirm.indexOf("waitForButler(priorImage, 300)"))
    const gate = body.slice(body.indexOf("let outcome"))
    expect(gate).toMatch(/^let outcome\n {4}try \{\n {6}outcome = completeGatedUpgrade\(\{/)
    expect(gate).toContain("} finally {\n      const left = removePsycheMarker(psycheDir(), planted.token)\n      if (left) warn(`the psyche marker was left in place: ${left}`)\n    }")
    expect(gate.indexOf("removePsycheMarker(psycheDir(), planted.token)")).toBeLessThan(gate.indexOf("if (!outcome.passed) process.exit(1)"))
  })
})

describe("the bundle sync key mount", () => {
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const { parseDockerManTemplateXml } = require("../../../deploy/unraid/docker-man-template-xml.cjs")
  const installed = [
    '<?xml version="1.0"?>\n',
    '<Container version="2">\n',
    "  <Name>ouro-butler</Name>\n",
    '  <Config Name="Trust" Target="/etc/ouro/trust/sanctuary" Mode="ro" Type="Path">/mnt/user/appdata/ouro-butler/trust/sanctuary</Config>\n',
    "</Container>\n",
  ].join("")

  it("is mounted read-only by docker create", () => {
    expect(upgrade.SYNC_MOUNT).toBe("/mnt/user/appdata/ouro-butler/sync:/run/ouro-sync:ro")
    const recreate = source.slice(source.indexOf("function recreateResident("), source.indexOf("export function psycheProblems"))
    expect(recreate).toContain('"-v", SYNC_MOUNT')
    expect(recreate.indexOf('"-v", SYNC_MOUNT')).toBeLessThan(recreate.indexOf("image(version)])"))
  })
  it("adds the read-only Config to the DockerMan template before </Container>, once", () => {
    const after = upgrade.withSyncConfig(installed, parseDockerManTemplateXml)
    expect(after).toBe(installed.replace("</Container>", `${upgrade.SYNC_CONFIG}\n</Container>`))
    const config = parseDockerManTemplateXml(after).children.find((child: { attributes: Record<string, string> }) => child.attributes.Target === "/run/ouro-sync")
    expect(config.attributes.Mode).toBe("ro")
    expect(config.attributes.Default).toBe("/mnt/user/appdata/ouro-butler/sync")
    expect(upgrade.withSyncConfig(after, parseDockerManTemplateXml)).toBe(after)
  })
  it("leaves a template the parser cannot read, or an insertion it does not accept, unchanged", () => {
    const broken = installed.replace("</Container>\n", "")
    expect(upgrade.withSyncConfig(broken, parseDockerManTemplateXml)).toBe(broken)
    let calls = 0
    const rejectsInsertion = (text: string) => (calls++ === 0 ? parseDockerManTemplateXml(text) : null)
    expect(upgrade.withSyncConfig(installed, rejectsInsertion)).toBe(installed)
  })
  it("is applied by pinTemplate, which warns when the Config is still missing", () => {
    const pin = source.slice(source.indexOf("function pinTemplate("), source.indexOf("// Every release pulls"))
    expect(pin).toContain("withSyncConfig(withoutPsycheConfig(")
    expect(pin).toContain("Config; add it before the next DockerMan Apply")
  })
  it("matches the Config the shipped sanctuary.xml carries", () => {
    const shipped = fs.readFileSync(path.resolve(__dirname, "../../../deploy/unraid/sanctuary.xml"), "utf8")
    expect(shipped).toContain(`${upgrade.SYNC_CONFIG}\n</Container>`)
    const config = parseDockerManTemplateXml(shipped).children.filter((child: { name: string; attributes: Record<string, string> }) => child.name === "Config" && child.attributes.Target === "/run/ouro-sync")
    expect(config).toHaveLength(1)
    expect(config[0].attributes.Mode).toBe("ro")
  })
})

// The host lock (deploy/unraid/ouro-host-lock.mjs) keeps eval runs off the Butler's host while it upgrades: the
// upgrade, and each of its rollbacks, waits while someone else holds it and never runs past it (#1760).
describe("the upgrade and its rollbacks wait for the host lock", () => {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let lock: any
  let root = ""
  let dir = ""
  beforeAll(async () => { lock = await import(/* @vite-ignore */ path.resolve(__dirname, "../../../deploy/unraid/ouro-host-lock.mjs")) })
  const setup = () => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), "upgrade-host-lock-"))
    dir = path.join(root, "ouro-host.d")
    return () => fs.rmSync(root, { recursive: true, force: true })
  }
  const clock = () => {
    let now = Date.now()
    const log: string[] = []
    return { log, opts: { now: () => now, sleep: (ms: number) => { now += ms }, log: (line: string) => log.push(line), pollMs: 1000, waitMs: 5000 } }
  }

  it("goes ahead at once when nobody holds the lock, without needing the lock script", () => {
    const done = setup()
    const c = clock()
    expect(upgrade.hostLockWait("the upgrade", { lockModule: null, dir, ...c.opts })).toBeNull()
    expect(c.log).toEqual([])
    done()
  })

  it("goes ahead under its own ship's token, and past a stale lock", () => {
    const done = setup()
    const own = lock.tryAcquire(dir, { holder: "butler:ship 1.0.0", ttlMs: 60_000, pid: null })
    expect(upgrade.hostLockWait("the upgrade", { lockModule: lock, dir, token: own.token, ...clock().opts })).toBeNull()
    lock.release(dir, own.token)
    lock.tryAcquire(dir, { holder: "eval gpt", ttlMs: 1, pid: null })
    const c = clock()
    expect(upgrade.hostLockWait("the rollback", { lockModule: lock, dir, ...c.opts, now: () => Date.now() + 10 })).toBeNull()
    done()
  })

  it("waits while an eval holds it, saying so once, and goes ahead when it is freed", () => {
    const done = setup()
    const held = lock.tryAcquire(dir, { holder: "eval c17 replay", ttlMs: 600_000, pid: null })
    const c = clock()
    let sleeps = 0
    const result = upgrade.hostLockWait("the rollback", { lockModule: lock, dir, ...c.opts, sleep: () => { if (++sleeps === 2) lock.release(dir, held.token) } })
    expect(result).toBeNull()
    expect(c.log).toEqual([expect.stringMatching(/^ {2}waiting: the host lock is held by eval c17 replay \(on .+\) until .+; the rollback waits for it$/)])
    done()
  })

  it("refuses once the wait runs out, and refuses at once when the lock exists but the script to read it is missing", () => {
    const done = setup()
    lock.tryAcquire(dir, { holder: "eval opus", ttlMs: 600_000, pid: null })
    expect(upgrade.hostLockWait("the upgrade", { lockModule: lock, dir, ...clock().opts })).toMatch(/^the host lock is held by eval opus \(on .+\) until .+, so the upgrade did not run$/)
    expect(upgrade.hostLockWait("the upgrade", { lockModule: null, dir, ...clock().opts })).toMatch(/ouro-host-lock\.mjs is not beside this script/)
    done()
  })

  it("loads the lock script from beside itself, gives none when it is not there, and passes a broken one's error on", async () => {
    expect(typeof (await upgrade.loadHostLock())?.blocker).toBe("function")
    expect(await upgrade.loadHostLock(new URL("file:///nonexistent/ouro-host-lock.mjs"))).toBeNull()
    const done = setup()
    const broken = path.join(root, "ouro-host-lock.mjs")
    fs.writeFileSync(broken, "export const = 1\n")
    await expect(upgrade.loadHostLock(new URL(`file://${broken}`))).rejects.toThrow()
    done()
  })

  it("takes over its ship's lock with its own pid, and hands it back to the ship when it exits", () => {
    const done = setup()
    const ship = lock.tryAcquire(dir, { holder: "butler:ship 1.0.0", ttlMs: 60_000, pid: null })
    const c = clock()
    const taken = upgrade.hostLockTake("the upgrade", { lockModule: lock, dir, token: ship.token, holder: "butler upgrade 1.0.0", pid: process.pid, ...c.opts })
    expect(taken).toEqual({ token: ship.token, adopted: true })
    const owner = JSON.parse(fs.readFileSync(path.join(dir, "owner.json"), "utf8"))
    expect(owner).toEqual(expect.objectContaining({ holder: "butler upgrade 1.0.0", token: ship.token, pid: process.pid }))
    expect(Date.parse(owner.expiresAt) - Date.now()).toBeGreaterThan(3 * 60 * 60 * 1000)
    upgrade.hostLockLeave(taken, { lockModule: lock, dir, holder: "butler:ship 1.0.0" })
    expect(JSON.parse(fs.readFileSync(path.join(dir, "owner.json"), "utf8"))).toEqual(expect.objectContaining({ holder: "butler:ship 1.0.0", token: ship.token, pid: null }))
    expect(lock.release(dir, ship.token)).toBe(true)
    done()
  })

  it("takes a lock of its own when run without a ship's token, and releases it when it exits", () => {
    const done = setup()
    const taken = upgrade.hostLockTake("the upgrade", { lockModule: lock, dir, token: undefined, holder: "butler upgrade 1.0.0", pid: process.pid, ...clock().opts })
    expect(taken).toEqual({ token: expect.stringMatching(/^[0-9a-f]{32}$/), adopted: false })
    expect(lock.tryAcquire(dir, { holder: "eval", ttlMs: 1000, pid: null }).acquired).toBe(false)
    upgrade.hostLockLeave(taken, { lockModule: lock, dir, holder: "unused" })
    expect(fs.existsSync(dir)).toBe(false)
    done()
  })

  it("waits for an eval's lock before taking it, refuses once the wait runs out, and goes ahead unlocked only where there is no lock at all", () => {
    const done = setup()
    const held = lock.tryAcquire(dir, { holder: "eval opus", ttlMs: 600_000, pid: null })
    const c = clock()
    let sleeps = 0
    const taken = upgrade.hostLockTake("the upgrade", { lockModule: lock, dir, holder: "butler upgrade", pid: process.pid, ...c.opts, sleep: () => { if (++sleeps === 2) lock.release(dir, held.token) } })
    expect(taken.token).toMatch(/^[0-9a-f]{32}$/)
    expect(c.log).toEqual([expect.stringMatching(/^ {2}waiting: the host lock is held by eval opus .+; the upgrade waits for it$/)])
    lock.release(dir, taken.token)
    lock.tryAcquire(dir, { holder: "eval gpt", ttlMs: 600_000, pid: null })
    expect(upgrade.hostLockTake("the upgrade", { lockModule: lock, dir, holder: "x", pid: process.pid, ...clock().opts })).toEqual({ refusal: expect.stringMatching(/^the host lock is held by eval gpt .+, so the upgrade did not run$/) })
    expect(upgrade.hostLockTake("the upgrade", { lockModule: null, dir, holder: "x", ...clock().opts })).toEqual({ refusal: expect.stringMatching(/ouro-host-lock\.mjs is not beside this script/) })
    fs.rmSync(dir, { recursive: true })
    expect(upgrade.hostLockTake("the upgrade", { lockModule: null, dir, holder: "x", ...clock().opts })).toEqual({ token: undefined, adopted: false })
    upgrade.hostLockLeave({ token: undefined, adopted: false }, { lockModule: null, dir, holder: "x" })
    done()
  })

  it("creates no lock when handing back one it no longer holds", () => {
    const done = setup()
    const ship = lock.tryAcquire(dir, { holder: "butler:ship", ttlMs: 60_000, pid: null })
    const taken = upgrade.hostLockTake("the upgrade", { lockModule: lock, dir, token: ship.token, holder: "butler upgrade", pid: process.pid, ...clock().opts })
    lock.release(dir, taken.token)
    upgrade.hostLockLeave(taken, { lockModule: lock, dir, holder: "butler:ship" })
    expect(fs.existsSync(dir)).toBe(false)
    done()
  })

  it("refuses at once, with the reason, when the lock cannot be taken for a reason other than a busy guard", () => {
    const done = setup()
    const broken = { ...lock, tryAcquire: () => { throw new Error("EACCES: permission denied, mkdir '/var/lock/ouro-host.d'") } }
    expect(upgrade.hostLockTake("the upgrade", { lockModule: broken, dir, holder: "x", pid: process.pid, ...clock().opts })).toEqual({ refusal: "the host lock could not be taken (EACCES: permission denied, mkdir '/var/lock/ouro-host.d'), so the upgrade did not run" })
    done()
  })

  it("keeps waiting through a busy guard instead of failing", () => {
    const done = setup()
    let calls = 0
    const busy = { ...lock, tryAcquire: (...args: unknown[]) => { if (++calls === 1) throw new Error("the host lock's guard /var/lock/ouro-host.d.guard is busy"); return lock.tryAcquire(...args) } }
    const c = clock()
    expect(upgrade.hostLockTake("the upgrade", { lockModule: busy, dir, holder: "x", pid: process.pid, ...c.opts }).token).toMatch(/^[0-9a-f]{32}$/)
    expect(c.log).toEqual([expect.stringMatching(/waiting: the host lock is held by an unknown holder/)])
    done()
  })

  it("says a rollback the lock kept from running failed, that the Butler may be down, and that the keeper retries it", () => {
    const text = upgrade.ROLLBACK_LOCKED("the host lock is held by eval opus (on sanctuary) until 2026-11-23T13:00:00.000Z, so the rollback did not run", "/x/lifecycle.mjs")
    expect(text).toMatch(/^ROLLBACK FAILED: the host lock is held by eval opus/)
    expect(text).toMatch(/may be down/)
    expect(text).toMatch(/keeper's authority boot retries the rollback/)
    expect(text).toContain("node /x/lifecycle.mjs upgrade-rollback")
  })

  it("checks before the upgrade changes anything and before each of its rollbacks", () => {
    const body = source.slice(source.indexOf("async function upgrade(version, rehearse"), source.indexOf("// ---- verify"))
    const first = body.indexOf('hostLockTake("the upgrade"')
    expect(first).toBeGreaterThan(0)
    expect(first).toBeLessThan(body.indexOf("stageIncomingPackage(version)"))
    expect(first).toBeLessThan(body.indexOf('docker(["pull"'))
    const rollbacks = [...body.matchAll(/\[lifecycle, "upgrade-rollback"\]/g)].map((m) => m.index!)
    expect(rollbacks).toHaveLength(2)
    expect(body).toContain('const rollbackLock = () => { const held = hostLockWait("the rollback", { lockModule: hostLock, token: taken.token })')
    expect(body).toContain('process.on("exit", () => hostLockLeave(taken')
    for (const at of rollbacks) {
      const before = body.slice(0, at)
      // The nearest lock check before each rollback comes after the previous rollback (or the helper's own text).
      expect(before.lastIndexOf("rollbackLock()")).toBeGreaterThan(Math.max(before.lastIndexOf('"upgrade-rollback"'), before.indexOf("const rollbackLock")))
    }
  })
})

describe("the Butler's name follows the image", () => {
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const { parseDockerManTemplateXml } = require("../../../deploy/unraid/docker-man-template-xml.cjs")
  const daemon = ["node", "/opt/ouro/dist/heart/daemon/daemon-entry.js", "--package-managed-agent"]

  it("reads the name from the image's entrypoint by the same rule as butler-agent.ts", async () => {
    const { butlerNameFromEntrypoint } = await import("../../heart/butler-agent")
    for (const entrypoint of [[...daemon, "butler"], [...daemon, "sanctuary"], [...daemon, "slugger"], daemon, ["node", "x.js"], null, "butler"]) {
      expect(upgrade.butlerNameFromEntrypoint(entrypoint), JSON.stringify(entrypoint)).toBe(butlerNameFromEntrypoint(entrypoint))
    }
    expect(upgrade.butlerNameFromEntrypoint([...daemon, "butler"])).toBe("butler")
    expect(upgrade.BUTLER_NAMES).toEqual(["butler", "sanctuary"])
  })

  it("names the container paths from the Butler name", () => {
    expect(upgrade.containerBundle("butler")).toBe("/home/ouro/AgentBundles/butler.ouro")
    expect(upgrade.psycheTarget("sanctuary")).toBe("/home/ouro/AgentBundles/sanctuary.ouro/psyche")
    expect(upgrade.trustTarget("butler")).toBe("/etc/ouro/trust/butler")
  })

  it("finds the host bundle on disk at each use, keeping sanctuary.ouro when neither or both are there", () => {
    const on = (...names: string[]) => (file: string) => names.some((name) => file === `/mnt/user/appdata/ouro-butler/agent/${name}.ouro`)
    expect(upgrade.hostBundle(on("sanctuary"))).toBe("/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro")
    expect(upgrade.hostBundle(on("butler"))).toBe("/mnt/user/appdata/ouro-butler/agent/butler.ouro")
    expect(upgrade.hostBundle(on())).toBe("/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro")
    expect(upgrade.hostBundle(on("butler", "sanctuary"))).toBe("/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro")
    expect(typeof upgrade.hostBundle()).toBe("string")
    expect(source).not.toMatch(/const (BUNDLE|POLICY) =/u)
  })

  it("mounts the bundle in every one-shot container where the image it runs names it", () => {
    const fenced = source.slice(source.indexOf("function fencedVaultRead("), source.indexOf("function sha12("))
    expect(fenced).toContain("const bundleMount = `type=bind,src=${hostBundle()},dst=${containerBundle(imageButlerName(image(version)))},readonly`")
    expect(fenced.split('"--mount", bundleMount').length).toBe(3)
    const rematerialise = source.slice(source.indexOf("function rematerialiseToken("), source.indexOf("function waitHealthy("))
    expect(rematerialise).toContain("const butler = imageButlerName(image(version))")
    expect(rematerialise).toContain('"--mount", `type=bind,src=${hostBundle()},dst=${containerBundle(butler)}`')
    expect(rematerialise).toContain("forceBwSync(name, butler)")
  })

  it("syncs the bw folder of the Butler the image runs, reading its agent.json from that Butler's bundle", () => {
    const script = upgrade.forceBwSyncScript("butler")
    expect(script).toContain('const NAME="butler";')
    expect(script).toContain('fs.readFileSync("/home/ouro/AgentBundles/butler.ouro/agent.json","utf8")')
    expect(script).toContain('const APP=bitwardenAppDataDir(NAME,resolveVaultConfig(NAME,cfg),"/home/ouro");')
    expect(script).toContain("readVaultUnlockSecret({agentName:NAME,email,serverUrl:url})")
    expect(script).not.toContain("readdirSync")
    expect(upgrade.forceBwSyncScript("sanctuary")).toContain('"/home/ouro/AgentBundles/sanctuary.ouro/agent.json"')
    expect(() => new Function("require", "process", upgrade.forceBwSyncScript("butler"))).not.toThrow()
  })

  it("hashes the bw folder from the vault config the daemon resolves, so a legacy or slashed URL finds the same folder", async () => {
    const identity = await import("../../heart/identity")
    const vaultUnlock = await import("../../repertoire/vault-unlock")
    const vault = { email: "butler@ouro.bot", serverUrl: "https://vault.ouroboros.bot/" }
    let appDir: string | undefined
    const fakeRequire = (id: string) => {
      if (id === "node:fs") return { readFileSync: () => JSON.stringify({ vault }) }
      if (id === "node:child_process") return { execFileSync: (_bin: string, _args: string[], options: { env: Record<string, string> }) => { appDir = options.env.BITWARDENCLI_APPDATA_DIR; return "session" } }
      if (id.endsWith("/heart/identity.js")) return identity
      if (id.endsWith("/repertoire/vault-unlock.js")) return { bitwardenAppDataDir: vaultUnlock.bitwardenAppDataDir, readVaultUnlockSecret: () => ({ secret: "unlock" }) }
      throw new Error(`unexpected require ${id}`)
    }
    new Function("require", "process", upgrade.forceBwSyncScript("butler"))(fakeRequire, { env: {}, stdout: { write: () => true } })
    expect(appDir).toBe(vaultUnlock.bitwardenAppDataDir("butler", identity.resolveVaultConfig("butler", vault), "/home/ouro"))
    expect(appDir).not.toBe(vaultUnlock.bitwardenAppDataDir("butler", vault, "/home/ouro"))
  })

  describe("a rename's predecessor", () => {
    const release = (files: Record<string, string>) => (file: string) => files[file] ?? null
    const ready = release({ "deploy/unraid/migrate-sanctuary-bundle.mjs": "const BUTLER_NAME_KEY = \"--butler-name\"", "dist/heart/external-events/router.js": "function externalEventAwaitRecordPath(" })
    it("lets an upgrade through when the name stays the same, whatever the running release holds", () => {
      expect(upgrade.renamePredecessorProblem("sanctuary", "sanctuary", () => null)).toBeNull()
      expect(upgrade.renamePredecessorProblem("butler", "butler", () => null)).toBeNull()
    })
    it.each([["sanctuary", "butler"], ["butler", "sanctuary"]])("lets a rename from %s to %s through only when the running release can take its rollback", (running, target) => {
      expect(upgrade.renamePredecessorProblem(running, target, ready)).toBeNull()
      expect(upgrade.renamePredecessorProblem(running, target, () => null)).toBe(`this upgrade renames the Butler from ${running} to ${target}, but the running release cannot take a rollback across that rename (its deploy/unraid/migrate-sanctuary-bundle.mjs and dist/heart/external-events/router.js predate it). Ship a release from after M2 step 4b ("Butler: what the rename needs first") with the name unchanged first, then the release that renames it`)
      // An M2 step 4a release: it has --butler-name but not the event Await lookup.
      expect(upgrade.renamePredecessorProblem(running, target, release({ "deploy/unraid/migrate-sanctuary-bundle.mjs": "--butler-name" }))).toContain("(its dist/heart/external-events/router.js predate it)")
    })
    it("names the markers the root lifecycle names, each found in this release's own source", async () => {
      const lifecycle = await import("../../heart/daemon/sanctuary-authority-root-lifecycle")
      expect(upgrade.BUTLER_RENAME_PREDECESSOR_MARKERS).toEqual(lifecycle.BUTLER_RENAME_PREDECESSOR_MARKERS)
      for (const [file, marker] of upgrade.BUTLER_RENAME_PREDECESSOR_MARKERS as Array<[string, string]>) {
        const sourceFile = file.replace(/^dist\//u, "src/").replace(/\.js$/u, ".ts")
        expect(fs.readFileSync(path.resolve(__dirname, "../../..", sourceFile), "utf8")).toContain(marker)
      }
    })
    it("is checked by preflight, the upgrade before it stages anything, and the install", () => {
      const preflight = source.slice(source.indexOf("function preflight("), source.indexOf("// Does the target image's own #vault"))
      expect(preflight).toContain("renamePredecessorIssue(version, runningImage)")
      const upgradeBody = source.slice(source.indexOf("async function upgrade("), source.indexOf("// ---- verify"))
      expect(upgradeBody.indexOf("renamePredecessorIssue(")).toBeLessThan(upgradeBody.indexOf("stageIncomingPackage(version)"))
      const installBody = source.slice(source.indexOf("function install("), source.indexOf("// Kill any leaked authority host process"))
      expect(installBody.indexOf("renamePredecessorIssue(version, rollbackImage)")).toBeLessThan(installBody.indexOf("  pauseCgroupReaper()\n  try {"))
    })
    it("tells the bundle migrate the target image's Butler name", () => {
      const body = source.slice(source.indexOf("function migrateBundle("), source.indexOf("// Host supervision for the root-authority gateway"))
      expect(body).toContain('"--operation", "migrate",\n      "--rollback-image-id", rollbackImage, "--target-image-id", imageId(version), "--butler-name", imageButlerName(image(version))]')
    })
  })

  describe("a leftover container-credentials handoff", () => {
    const runtime = "/mnt/user/appdata/ouro-butler/runtime/.ouro-cli"
    const handoff = (...agents: unknown[]) => JSON.stringify({ credentials: agents.map((agentName) => ({ agentName })) })
    it("passes when there is none, or every one names the image's Butler", () => {
      expect(upgrade.credentialHandoffIssue("butler", () => null)).toBeNull()
      expect(upgrade.credentialHandoffIssue("sanctuary", (file: string) => (file.endsWith(".consuming") ? handoff("sanctuary") : null))).toBeNull()
      expect(upgrade.credentialHandoffIssue("butler", () => handoff("butler"))).toBeNull()
    })
    it("refuses one naming another agent, in the file or its claim", () => {
      expect(upgrade.credentialHandoffIssue("butler", (file: string) => (file === `${runtime}/container-credentials.json` ? handoff("sanctuary") : null)))
        .toBe(`${runtime}/container-credentials.json names "sanctuary", not butler, so the new Butler would refuse to start; quarantine it before the upgrade`)
      expect(upgrade.credentialHandoffIssue("butler", (file: string) => (file.endsWith(".consuming") ? handoff("butler", "sanctuary") : null))).toContain(".consuming names \"sanctuary\"")
    })
    it("refuses one it cannot read", () => {
      expect(upgrade.credentialHandoffIssue("butler", () => "not json")).toContain("cannot be read as a credential handoff")
      expect(upgrade.credentialHandoffIssue("butler", () => "{}")).toContain("cannot be read as a credential handoff")
    })
    it("is checked by preflight, against the target image's Butler", () => {
      const body = source.slice(source.indexOf("function preflight("), source.indexOf("// Does the target image's own #vault"))
      expect(body).toContain("credentialHandoffIssue(imageButlerName(image(version)))")
      expect(upgrade.credentialHandoffIssue("butler")).toBeNull()
    })
  })

  describe("pinning the DockerMan template", () => {
    const reference = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.2000"
    const config = (target: string, host: string) => `  <Config Name="${target.includes("trust") ? "Trust" : "Bundle"}" Target="${target}" Default="${host}" Mode="rw" Type="Path">${host}</Config>\n`
    const sync = '  <Config Name="Bundle sync key (read-only)" Target="/run/ouro-sync" Default="/mnt/user/appdata/ouro-butler/sync" Mode="ro" Type="Path">/mnt/user/appdata/ouro-butler/sync</Config>\n'
    const template = (name: string, { trust = name, extra = "" }: { trust?: string; extra?: string } = {}) => [
      '<?xml version="1.0"?>\n<Container version="2">\n  <Name>ouro-butler</Name>\n',
      "  <Repository>ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.1999</Repository>\n",
      config(`/home/ouro/AgentBundles/${name}.ouro`, "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro"),
      config(`/etc/ouro/trust/${trust}`, "/mnt/user/appdata/ouro-butler/trust/sanctuary"),
      extra, sync, "</Container>\n",
    ].join("")
    const pinned = (name: string) => template(name).replace("0.1.0-alpha.1999", "0.1.0-alpha.2000")

    it("moves the bundle and trust Targets to butler for a butler image, keeping the host folders", () => {
      expect(upgrade.pinTemplateText(template("sanctuary"), reference, "butler", parseDockerManTemplateXml)).toEqual({ text: pinned("butler"), warnings: [], skipped: false })
    })
    it("leaves a sanctuary template's Targets alone for a sanctuary image", () => {
      expect(upgrade.pinTemplateText(template("sanctuary"), reference, "sanctuary", parseDockerManTemplateXml)).toEqual({ text: pinned("sanctuary"), warnings: [], skipped: false })
    })
    it("moves a butler template back for a sanctuary image, and finishes a half-moved one", () => {
      expect(upgrade.pinTemplateText(template("butler"), reference, "sanctuary", parseDockerManTemplateXml).text).toBe(pinned("sanctuary"))
      expect(upgrade.pinTemplateText(template("butler", { trust: "sanctuary" }), reference, "butler", parseDockerManTemplateXml).text).toBe(pinned("butler"))
    })
    it("drops a psyche Config under either name before moving the Targets", () => {
      const psyche = config("/home/ouro/AgentBundles/sanctuary.ouro/psyche", "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro/psyche")
      expect(upgrade.pinTemplateText(template("sanctuary", { extra: psyche }), reference, "butler", parseDockerManTemplateXml).text).toBe(pinned("butler"))
    })
    it("fails instead of warning when a butler image's template cannot be moved", () => {
      const noParser = upgrade.pinTemplateText(template("sanctuary"), reference, "butler", null, "ENOENT")
      expect(noParser).toEqual({ problem: "the DockerMan template parser could not be loaded (ENOENT)" })
      expect(upgrade.pinTemplateText(template("sanctuary").replace("ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.1999", "elsewhere/image:1"), reference, "butler", parseDockerManTemplateXml))
        .toEqual({ problem: "the DockerMan template's Repository is not recognised" })
      const trustConfig = config("/etc/ouro/trust/sanctuary", "/mnt/user/appdata/ouro-butler/trust/sanctuary")
      // The live install's template has no trust Config (the root lifecycle mounts it): only the bundle Target moves.
      const noTrust = template("sanctuary").replace(trustConfig, "")
      const movedNoTrust = upgrade.pinTemplateText(noTrust, reference, "butler", parseDockerManTemplateXml)
      expect(movedNoTrust.text).toContain('Target="/home/ouro/AgentBundles/butler.ouro"')
      expect(movedNoTrust.text).not.toContain('Target="/home/ouro/AgentBundles/sanctuary.ouro"')
      expect(movedNoTrust.text).not.toContain("/etc/ouro/trust/")
      // And a rollback moves it back.
      const backNoTrust = upgrade.pinTemplateText(movedNoTrust.text!, reference, "sanctuary", parseDockerManTemplateXml)
      expect(backNoTrust.text).toContain('Target="/home/ouro/AgentBundles/sanctuary.ouro"')
      expect(backNoTrust.text).not.toContain("/etc/ouro/trust/")
      const twoTrusts = template("sanctuary", { extra: config("/etc/ouro/trust/butler", "/mnt/user/appdata/ouro-butler/trust/sanctuary") })
      expect(upgrade.pinTemplateText(twoTrusts, reference, "butler", parseDockerManTemplateXml)).toEqual({ problem: "the DockerMan template does not have exactly one bundle Config and at most one trust Config" })
      const noBundle = template("sanctuary").replace(config("/home/ouro/AgentBundles/sanctuary.ouro", "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro"), "")
      expect(upgrade.pinTemplateText(noBundle, reference, "butler", parseDockerManTemplateXml)).toEqual({ problem: "the DockerMan template does not have exactly one bundle Config and at most one trust Config" })
    })
    it("keeps today's warnings for a sanctuary image, whatever the template", () => {
      expect(upgrade.pinTemplateText(template("sanctuary"), reference, "sanctuary", null, "ENOENT")).toEqual({
        text: pinned("sanctuary"), skipped: false,
        warnings: ["could not load the DockerMan template parser (ENOENT); psyche Config left in place, sync key Config not added"],
      })
      const odd = template("sanctuary").replace("ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.1999", "elsewhere/image:1")
      expect(upgrade.pinTemplateText(odd, reference, "sanctuary", parseDockerManTemplateXml)).toEqual({ text: odd, warnings: ["DockerMan template Repository not recognised; left unchanged"], skipped: true })
      const noTrust = template("sanctuary").replace(config("/etc/ouro/trust/sanctuary", "/mnt/user/appdata/ouro-butler/trust/sanctuary"), "").replace(sync, "")
      expect(upgrade.pinTemplateText(noTrust, reference, "sanctuary", parseDockerManTemplateXml).warnings).toEqual([])
      const psyche = config("/home/ouro/AgentBundles/sanctuary.ouro/psyche", "/x")
      expect(upgrade.pinTemplateText(template("sanctuary", { extra: psyche + psyche }), reference, "sanctuary", parseDockerManTemplateXml).warnings).toEqual(["DockerMan template still has a psyche Config; remove it before the next DockerMan Apply"])
    })
    it("adds the sync key Config, or warns when it could not", () => {
      const bare = template("sanctuary").replace(sync, "")
      expect(upgrade.pinTemplateText(bare, reference, "butler", parseDockerManTemplateXml).text).toContain('Target="/run/ouro-sync"')
      expect(upgrade.pinTemplateText(bare, reference, "sanctuary", null, "x").warnings).toContain("DockerMan template has no /run/ouro-sync Config; add it before the next DockerMan Apply")
    })
    it("says when a template must move to the image's name", () => {
      expect(upgrade.templateNeedsButlerName(template("sanctuary"), "sanctuary")).toBe(false)
      expect(upgrade.templateNeedsButlerName("<Container/>", "sanctuary")).toBe(false)
      expect(upgrade.templateNeedsButlerName(template("sanctuary"), "butler")).toBe(true)
      expect(upgrade.templateNeedsButlerName(template("butler"), "butler")).toBe(false)
      expect(upgrade.templateNeedsButlerName(template("butler"), "sanctuary")).toBe(true)
      expect(upgrade.templateNeedsButlerName(template("sanctuary", { trust: "butler" }), "sanctuary")).toBe(true)
    })
    it("refuses a move it cannot make exactly", () => {
      expect(upgrade.withButlerTargets("not xml", "butler", parseDockerManTemplateXml)).toEqual({ problem: "the DockerMan template cannot be parsed" })
      const twice = template("sanctuary").replace("</Container>", '  <Overview>mounts Target="/home/ouro/AgentBundles/sanctuary.ouro"</Overview>\n</Container>')
      expect(upgrade.withButlerTargets(twice, "butler", parseDockerManTemplateXml)).toEqual({ problem: 'the DockerMan template has Target="/home/ouro/AgentBundles/sanctuary.ouro" more than once' })
      let calls = 0
      const rejectsResult = (text: string) => (calls++ === 0 ? parseDockerManTemplateXml(text) : null)
      expect(upgrade.withButlerTargets(template("sanctuary"), "butler", rejectsResult)).toEqual({ problem: "moving the DockerMan template's bundle and trust Targets did not leave exactly those moved" })
      expect(upgrade.withButlerTargets(template("butler"), "butler", parseDockerManTemplateXml)).toEqual({ text: template("butler") })
    })
    it("is checked before the upgrade changes anything, and fails the pin instead of warning", () => {
      const body = source.slice(source.indexOf("async function upgrade(version, rehearse"), source.indexOf("// ---- verify"))
      expect(body.indexOf("const pinProblem = templatePinProblem(version)")).toBeGreaterThan(0)
      expect(body.indexOf("const pinProblem = templatePinProblem(version)")).toBeLessThan(body.indexOf("pauseSupervision()"))
      const pin = source.slice(source.indexOf("function pinTemplate("), source.indexOf("// Every release pulls"))
      expect(pin).toContain("if (pin.problem) fail(")
      expect(pin).toContain("imageButlerName(image(version))")
      const preflight = source.slice(source.indexOf("function preflight("), source.indexOf("// Does the target image's own #vault"))
      expect(preflight).toContain("templatePinProblem(version)")
    })
  })
})
