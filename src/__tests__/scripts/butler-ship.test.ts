import { readFileSync } from "node:fs"
import * as path from "node:path"
import { pathToFileURL } from "node:url"
import { describe, expect, it } from "vitest"

type Res = { code: number; stdout: string; stderr: string }
type Lib = Record<string, any>
const fixture = (name: string) => readFileSync(path.resolve("src/__tests__/scripts/fixtures", name), "utf8")
const lib = (): Promise<Lib> => import(pathToFileURL(path.resolve("scripts/butler-ship-lib.mjs")).href)
const cli = (): Promise<Lib> => import(pathToFileURL(path.resolve("scripts/butler-ship.mjs")).href)

const ok = (stdout = ""): Res => ({ code: 0, stdout, stderr: "" })
const nok = (stderr = "boom", code = 1): Res => ({ code, stdout: "", stderr })

describe("butler-ship pure logic", () => {
  it("parses args with defaults, env host and flags", async () => {
    const { parseShipArgs } = await lib()
    expect(parseShipArgs(["0.1.0-alpha.873"], {})).toEqual({ version: "0.1.0-alpha.873", host: "sanctuary", noGate: false, noBaseline: false, plant: undefined, dryRun: false })
    expect(parseShipArgs(["0.1.0-alpha.873"], { BUTLER_HOST: "tower" }).host).toBe("tower")
    expect(parseShipArgs(["--host", "h", "1.2.3", "--plant", "books-up", "--dry-run"], { BUTLER_HOST: "x" })).toMatchObject({ host: "h", plant: "books-up", dryRun: true })
    expect(parseShipArgs(["1.2.3", "--no-gate"]).noGate).toBe(true)
    expect(parseShipArgs(["1.2.3", "--no-baseline"]).noBaseline).toBe(true)
  })

  it("rejects bad args", async () => {
    const { parseShipArgs } = await lib()
    expect(() => parseShipArgs([])).toThrow(/semver/)
    expect(() => parseShipArgs(["1.2.3; rm -rf"])).toThrow(/semver/)
    expect(() => parseShipArgs(["1.2.3", "--bogus"])).toThrow(/Usage/)
    expect(() => parseShipArgs(["1.2.3", "2.0.0"])).toThrow(/Usage/)
    expect(() => parseShipArgs(["1.2.3", "--host", "a b"])).toThrow(/alias/)
    expect(() => parseShipArgs(["1.2.3", "--plant", "x;y"])).toThrow(/case id/)
    expect(() => parseShipArgs(["1.2.3", "--no-gate", "--plant", "books-up"])).toThrow(/cannot be combined/)
  })

  it("maps a version to its merge commit", async () => {
    const { findReleaseCommit } = await lib()
    const commits = [{ sha: "a", commit: { message: "Idempotent steward (0.1.0-alpha.871) (#1053)\n\nbody" } }, { sha: "b", commit: { message: "Other (0.1.0-alpha.870) (#1052)" } }, { sha: "c", commit: {} }]
    expect(findReleaseCommit(commits, "0.1.0-alpha.870")).toBe("b")
    expect(findReleaseCommit(commits, "0.1.0-alpha.871")).toBe("a")
    expect(findReleaseCommit(commits, "0.1.0-alpha.9")).toBeUndefined()
    expect(findReleaseCommit(undefined, "1.0.0")).toBeUndefined()
  })

  it("reads coverage-gate state", async () => {
    const { coverageState } = await lib()
    expect(coverageState([{ status: "completed", conclusion: "failure" }, { status: "completed", conclusion: "success" }])).toBe("success")
    expect(coverageState([{ status: "completed", conclusion: "failure" }])).toBe("failure")
    expect(coverageState([{ status: "in_progress", conclusion: "" }])).toBe("pending")
    expect(coverageState([])).toBe("pending")
    expect(coverageState(null)).toBe("pending")
  })

  it("extracts the version from a container image reference", async () => {
    const { imageFromConfig } = await lib()
    expect(imageFromConfig("ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.868\n")).toBe("0.1.0-alpha.868")
    expect(imageFromConfig("ghcr.io/ourostack/butler:0.2.0-alpha.1\n")).toBe("0.2.0-alpha.1")
    expect(imageFromConfig("ouroboros-butler:1.0.0")).toBe("1.0.0")
    expect(imageFromConfig("sha256:abc")).toBeUndefined()
  })

  it("classifies terminal lines from real logs", async () => {
    const { classifyLog } = await lib()
    expect(classifyLog(fixture("butler-upgrade-868-gate-fail.log"))).toEqual({ terminal: "rolled_back" })
    expect(classifyLog(fixture("butler-upgrade-870-gate-pass.log"))).toEqual({ terminal: "kept", gated: true })
    expect(classifyLog("UPGRADE done — 1.0.0 live (NOT gate-verified). Run verify.")).toEqual({ terminal: "kept", gated: false })
    expect(classifyLog("\nREFUSING: replay peers are not provisioned")).toEqual({ terminal: "refused" })
    expect(classifyLog("!! upgrade FAILED: x\nROLLBACK FAILED: y")).toEqual({ terminal: "failed" })
    expect(classifyLog(fixture("butler-upgrade-failed-rolled-back.log"))).toEqual({ terminal: "rolled_back" })
    expect(classifyLog(fixture("butler-upgrade-rollback-failed.log"))).toEqual({ terminal: "failed" })
    expect(classifyLog("!! upgrade FAILED: x\n!! rolling back to the predecessor")).toEqual({ terminal: "failed" })
    expect(classifyLog(fixture("butler-upgrade-process-gone.log"))).toEqual({ terminal: undefined })
    expect(classifyLog("== upgrade\n  ok   step")).toEqual({ terminal: undefined })
  })

  it("parses case lines and the summary", async () => {
    const { parseCases } = await lib()
    const failed = parseCases(fixture("butler-upgrade-868-gate-fail.log"))
    expect(failed.cases).toHaveLength(8)
    expect(failed.cases[1]).toMatchObject({ id: "books-up", status: "fail" })
    expect(failed.summary).toEqual({ ok: false, passed: 7, skipped: 0, failed: ["books-up"] })
    expect(parseCases("nothing").summary).toBeUndefined()
    expect(parseCases('{"id":"broken').cases).toEqual([{ raw: '{"id":"broken' }])
  })

  it("parses verify output and the rolled-back image", async () => {
    const { parseVerify, rolledBackImage } = await lib()
    const v = parseVerify(fixture("butler-verify-868.log"))
    expect(v.running_image).toBe("ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.868")
    expect(v.checks).toHaveLength(2)
    expect(parseVerify("  FAIL butler: down\r\n")).toEqual({ checks: [{ ok: false, line: "FAIL butler: down" }], running_image: undefined })
    expect(rolledBackImage(fixture("butler-upgrade-868-gate-fail.log"))).toBe("ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.868")
    expect(rolledBackImage("none")).toBeUndefined()
  })

  it("builds the result JSON and exit code", async () => {
    const { buildResult } = await lib()
    const kept = buildResult({ version: "0.1.0-alpha.870", terminal: "kept", log: "/l", logText: fixture("butler-upgrade-870-gate-pass.log"), verifyText: fixture("butler-verify-868.log"), verifyCode: 0 })
    expect(kept.exitCode).toBe(0)
    expect(kept.result).toMatchObject({ result: "kept", running_image: "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.868", verify_green: true, log: "/l" })
    expect(kept.result.summary.ok).toBe(true)
    const rolled = buildResult({ version: "v", terminal: "rolled_back", log: "/l", logText: fixture("butler-upgrade-868-gate-fail.log"), verifyText: undefined, verifyCode: 1 })
    expect(rolled.exitCode).toBe(1)
    expect(rolled.result.running_image).toBe("ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.868")
    const bare = buildResult({ version: "v", terminal: "failed", log: "/l", logText: "", verifyText: "", verifyCode: 1 })
    expect(bare.result.running_image).toBeNull()
    expect(bare.result).not.toHaveProperty("summary")
    expect(buildResult({ version: "v", terminal: "kept", log: "/l", logText: "", verifyText: "  FAIL x", verifyCode: 0 }).exitCode).toBe(1)
  })
})

const V = "0.1.0-alpha.870"
const SHA = "abc123"
const LIVE = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.868"
const state = (...lines: string[]) => ok(`${[...lines, "@@END"].join("\n")}\n`)

type Script = { gh?: (a: string[]) => Res; ssh?: (cmd: string, n: number) => Res; npm?: (a: string[]) => Res }

async function harness(script: Script = {}, opts: Record<string, unknown> = {}, timing: Record<string, number> = { poll: 1 }) {
  const { ship } = await lib()
  const calls: string[] = []
  const out: string[] = []
  const scp: string[] = []
  const mergedAt = Date.parse("2026-10-08T12:00:00Z")
  let clock = mergedAt + 60_000
  let sshN = 0
  const commits = JSON.stringify([{ sha: SHA, commit: { message: `Thing (${V}) (#1)`, committer: { date: "2026-10-08T12:00:00Z" } } }])
  const deps = {
    gh: async (a: string[]) => {
      calls.push(`gh ${a.join(" ")}`)
      if (script.gh) { const r = script.gh(a); if (r) return r }
      if (a[0] === "api" && a[1].includes("commits?")) return ok(commits)
      if (a[0] === "api" && a[1].includes("/git/")) return nok("Not Found")
      if (a[0] === "run") return ok(JSON.stringify([{ status: "completed", conclusion: "success" }]))
      return ok("FILE BODY")
    },
    ssh: async (_h: string, cmd: string) => {
      calls.push(`ssh ${cmd}`)
      sshN += 1
      if (script.ssh) { const r = script.ssh(cmd, sshN); if (r) return r }
      if (cmd.includes("@@LIVE")) return state(`@@LIVE:${LIVE} running/healthy`)
      if (cmd.includes("@@CUTOVER")) return ok("@@CUTOVER:0\n")
      if (cmd.includes("name=^ouro-eval-")) return ok()
      if (cmd.includes("manifest inspect")) return ok()
      if (cmd.includes(" preflight ")) return ok("PREFLIGHT GREEN — run `upgrade` (detached).\n")
      if (cmd.includes("cat /var/log")) return ok(`${fixture("butler-upgrade-870-gate-pass.log")}\n@@RUNNING:0\n`)
      if (cmd.endsWith(" verify")) return ok(fixture("butler-verify-868.log"))
      return ok("started")
    },
    npm: async (a: string[]) => {
      calls.push(`npm ${a.join(" ")}`)
      if (script.npm) { const r = script.npm(a); if (r) return r }
      return nok("npm error code E404")
    },
    scp: async (l: string, h: string, r: string) => { scp.push(`${path.basename(l)}->${h}:${r}`); return ok() },
    writeTemp: (name: string, content: string) => `/tmp/${name}:${content}`.split(":")[0],
    sleep: async (ms: number) => { clock += ms },
    now: () => clock,
    log: (l: string) => out.push(l),
  }
  const options = { version: V, host: "sanctuary", noGate: false, plant: undefined, dryRun: false, ...opts }
  return { run: () => ship(options, deps, timing), calls, out, scp, tick: (ms: number) => { clock += ms } }
}

describe("butler-ship orchestrator", () => {
  it("ships a release end to end and reports kept", async () => {
    const h = await harness()
    const r = await h.run()
    expect(r.exitCode).toBe(0)
    expect(r.result).toMatchObject({ version: V, result: "kept", log: expect.stringMatching(new RegExp(`^/var/log/ouro-upgrade-${V}\\.\\d+\\.log$`)) })
    expect(h.calls).toContain(`ssh mkdir -p /tmp/ouro-ship-${V}/`)
    for (const [n, name] of ["sanctuary-butler-upgrade.mjs", "sanctuary-replay-gate.mjs"].entries()) {
      const arriving = h.scp[n]!.split(":")[1]!
      expect(arriving).toMatch(new RegExp(`^/tmp/ouro-ship-${V}/${name}\\.\\d+$`))
      expect(h.calls).toContain(`ssh mv -f ${arriving} /tmp/ouro-ship-${V}/${name}`)
    }
    expect(h.calls.some((c) => c.includes("contents/deploy/unraid/sanctuary-butler-upgrade.mjs?ref=abc123"))).toBe(true)
    const start = h.calls.find((c) => c.includes("butler-upgrade.mjs upgrade"))!
    expect(start).toContain(`/tmp/ouro-ship-${V}/sanctuary-butler-upgrade.mjs upgrade ${V} > /var/log/ouro-upgrade-${V}.`)
    expect(start).not.toContain("--no-gate")
    expect(h.out.some((l) => l.startsWith('{"id":"books-up"'))).toBe(true)
    expect(h.out.at(-1)).toContain('"result":"kept"')
  })

  it("passes --no-gate and --plant through", async () => {
    const a = await harness({}, { noGate: true })
    await a.run()
    expect(a.calls.find((c) => c.includes("setsid nohup"))).toContain("upgrade 0.1.0-alpha.870 --no-gate >")
    const b = await harness({}, { plant: "books-up" })
    await b.run()
    expect(b.calls.find((c) => c.includes("butler-upgrade.mjs upgrade "))).toContain("--plant books-up")
  })

  it("reports a rollback with exit 1", async () => {
    const h = await harness({ ssh: (cmd) => (cmd.includes("cat /var/log") ? ok(`${fixture("butler-upgrade-868-gate-fail.log")}\n@@RUNNING:0\n`) : (undefined as unknown as Res)) })
    const r = await h.run()
    expect(r.exitCode).toBe(1)
    expect(r.result.result).toBe("rolled_back")
    expect(r.result.summary.failed).toEqual(["books-up"])
  })

  // Nothing is reserved on the host: each ship reads what runs there, keyed by the release its log is named after.
  const UPGRADE_LOG = `/var/log/ouro-upgrade-${V}.17.log`
  const BASELINE_LOG = `/var/log/ouro-baseline-${V}.17.log`
  const IMAGE = `ghcr.io/ourostack/ouroboros-butler:${V}`
  const before = `@@LIVE:${LIVE} running/healthy`
  const started = (calls: string[]) => calls.filter((c) => c.includes("setsid"))
  /** Answers each look at the host in turn, repeating the last. */
  const hostSays = (...answers: Res[]) => {
    let n = 0
    return { ssh: (cmd: string) => (cmd.includes("@@LIVE") ? answers[Math.min(n++, answers.length - 1)]! : (undefined as unknown as Res)) }
  }

  it("ships a release that is already live by verifying it only, so a second ship changes nothing", async () => {
    for (const lines of [[], [`@@PINNED:${IMAGE}`]]) {
      const h = await harness(hostSays(state(`@@LIVE:${IMAGE} running/healthy`, ...lines)))
      expect(await h.run()).toMatchObject({ exitCode: 0, result: { result: "kept", log: null, cases: [], baseline: { skipped: "already live" } } })
      expect(started(h.calls)).toEqual([])
      expect(h.scp).toEqual([])
      expect(h.calls.at(-1)).toBe("ssh /usr/local/bin/node /mnt/user/appdata/ouro-authority/package/deploy/unraid/sanctuary-butler-upgrade.mjs verify")
    }
    const planted = await harness(hostSays(state(`@@LIVE:${IMAGE} running/healthy`)), { plant: "books-up" })
    await expect(planted.run()).rejects.toThrow(/already live, too late to plant a failure/)
    const joined = await harness(hostSays(state(before, `@@RUNNING:7:${UPGRADE_LOG}`)), { plant: "books-up" })
    await expect(joined.run()).rejects.toThrow(/already upgrading, too late to plant a failure/)
  })

  /** Answers the first read of each new detached run's log with `ends`, then as usual. */
  const runsEnding = (looks: Res[], ends: string[]) => {
    const host = hostSays(...looks)
    return { ssh: (cmd: string) => (cmd.includes("cat /var/log") && ends.length ? ok(`${ends.shift()}\n@@RUNNING:0\n`) : host.ssh(cmd)) }
  }

  it("rolls back an upgrade that died partway, whichever release it was, then ships from the start", async () => {
    const h = await harness(runsEnding([state(before, "@@UNFINISHED"), state(before)], ["== rolling back\n\nRECOVERED — the unfinished upgrade was rolled back; the Butler runs x"]))
    expect((await h.run()).result.result).toBe("kept")
    const runs = started(h.calls)
    expect(runs).toHaveLength(3)
    expect(runs[0]).toContain("/sanctuary-butler-upgrade.mjs recover >")
    expect(runs[0]).not.toContain("OURO_REPLAY_BASELINE")
    expect(runs[1]).toContain("sanctuary-replay-gate.mjs run >")
    expect(runs[2]).toContain(`upgrade ${V} >`)
    expect(h.calls.findIndex((c) => c.includes(" preflight "))).toBeGreaterThan(h.calls.indexOf(runs[0]!))
    const stuck = await harness(runsEnding([state(before, "@@UNFINISHED")], ["REFUSING: ROLLBACK FAILED: docker is down"]))
    expect(await stuck.run()).toMatchObject({ exitCode: 1, result: { result: "failed" } })
  })

  it("finishes a live release whose template was never pinned, without a preflight or a baseline", async () => {
    const h = await harness(hostSays(state(`@@LIVE:${IMAGE} running/healthy`, `@@PINNED:${LIVE}`)))
    expect((await h.run()).result).toMatchObject({ result: "kept", baseline: { skipped: "already live" } })
    expect(started(h.calls)).toHaveLength(1)
    expect(started(h.calls)[0]).toContain(`upgrade ${V} >`)
    expect(h.calls.some((c) => c.includes(" preflight "))).toBe(false)
  })

  it("joins the ship whose process started first when two start together", async () => {
    const refused = "\nREFUSING: an upgrade to x is already running (pid 7); nothing was changed"
    const theirs = state(before, `@@RUNNING:7:${UPGRADE_LOG}`)
    const upgrade = await harness(runsEnding([state(before), state(before), theirs], [refused]), { noBaseline: true })
    expect((await upgrade.run()).result).toMatchObject({ result: "kept", log: UPGRADE_LOG })
    const gate = await harness(runsEnding([state(before), state(before), state(before, `@@RUNNING:9:${BASELINE_LOG}`), state(before)], ["a replay gate is already running (pid 9), and two gates would spoil each other's results; nothing was run"]))
    expect((await gate.run()).result).toMatchObject({ result: "kept", baseline: { log: BASELINE_LOG } })
  })

  it.each([["absent", before], ["unpinned", `@@LIVE:${IMAGE} running/healthy`]])("tries once more after a refusal, then stops if what refused it still can't be seen (%s)", async (_state, live) => {
    const refused = "\\nREFUSING: a replay gate is already running (pid 7); nothing was changed"
    const looks = state(live, `@@PINNED:${LIVE}`)
    const h = await harness(runsEnding([looks], [refused, refused, refused]), { noBaseline: true })
    await expect(h.run()).rejects.toThrow(/something this ship can't follow is upgrading or replaying on sanctuary/)
    expect(started(h.calls)).toHaveLength(2)
    const ended = await harness(runsEnding([looks], [refused]), { noBaseline: true })
    expect((await ended.run()).result.result).toBe("kept")
  })

  it("prepares again when the host changed under it after its preflight", async () => {
    const h = await harness(runsEnding([state(before), state(before, "@@UNFINISHED"), state(before, "@@UNFINISHED"), state(before)], ["x\nRECOVERED — rolled back"]), { noBaseline: true })
    expect((await h.run()).result.result).toBe("kept")
    expect(h.calls.filter((c) => c.includes(" preflight "))).toHaveLength(2)
  })

  it("follows an earlier ship of the same release that is still upgrading, by the log it writes", async () => {
    // Its upgrade, that upgrade's gate and its lifecycle; a process that ended between the two looks has no log.
    const h = await harness(hostSays(state(before, "@@RUNNING:6:", `@@RUNNING:7:${UPGRADE_LOG}`, `@@RUNNING:8:${UPGRADE_LOG}`, "@@RUNNING:9:pipe:[123]")))
    expect((await h.run()).result).toMatchObject({ result: "kept", log: UPGRADE_LOG, baseline: { skipped: "an earlier ship ran it" } })
    expect(started(h.calls)).toEqual([])
    expect(h.scp).toEqual([])
    expect(h.calls.some((c) => c.includes(`cat ${UPGRADE_LOG} `) && c.includes(`[ "$(readlink /proc/$p/fd/1)" = ${UPGRADE_LOG} ]`))).toBe(true)
  })

  it("follows an earlier ship's baseline, then upgrades with its results", async () => {
    const h = await harness(hostSays(state(before, `@@RUNNING:9:${BASELINE_LOG}`), state(before)))
    expect((await h.run()).result).toMatchObject({ result: "kept", baseline: { log: BASELINE_LOG } })
    expect(started(h.calls)).toHaveLength(1)
    expect(started(h.calls)[0]).toContain(`OURO_REPLAY_BASELINE=${BASELINE_LOG} setsid`)
  })

  it("looks again before the baseline and before the upgrade, and joins what another ship did meanwhile", async () => {
    const theirBaseline = await harness(hostSays(state(before), state(before, `@@RUNNING:9:${BASELINE_LOG}`), state(before)))
    await theirBaseline.run()
    expect(started(theirBaseline.calls).filter((c) => c.includes("replay-gate.mjs run"))).toEqual([])
    const theirUpgrade = await harness(hostSays(state(before), state(before), state(before, `@@RUNNING:7:${UPGRADE_LOG}`)))
    expect((await theirUpgrade.run()).result).toMatchObject({ result: "kept", log: UPGRADE_LOG })
    expect(started(theirUpgrade.calls).some((c) => c.includes(`upgrade ${V}`))).toBe(false)
    const liveNow = await harness(hostSays(state(before), state(before), state(`@@LIVE:${IMAGE} running/healthy`)))
    expect((await liveNow.run()).result).toMatchObject({ result: "kept", log: null })
  })

  it("changes nothing while another release or a hand-run gate is at work, or when the host can't be read", async () => {
    // alpha.87 is a prefix of this release's number, not this release.
    for (const log of ["/var/log/ouro-upgrade-0.1.0-alpha.87.17.log", "/dev/pts/0", "pipe:[123]"]) {
      const h = await harness(hostSays(state(before, `@@RUNNING:7:${log}`)))
      await expect(h.run()).rejects.toThrow(`sanctuary is busy with another upgrade, rollback or gate (pid 7, writing ${log}); nothing was changed`)
      expect(started(h.calls)).toEqual([])
    }
    for (const bad of [nok("ssh down", 255), ok("@@LIVE:")]) {
      const h = await harness(hostSays(bad))
      await expect(h.run()).rejects.toThrow(/couldn't read what sanctuary is running/)
      expect(h.scp).toEqual([])
    }
  })

  it("streams new case lines across polls and waits while running", async () => {
    const lines = fixture("butler-upgrade-870-gate-pass.log").split("\n")
    const partial = lines.slice(0, 5).join("\n")
    const h = await harness({ ssh: (cmd, n) => {
      if (!cmd.includes("cat /var/log")) return undefined as unknown as Res
      return n % 2 ? ok(`${partial}\n@@RUNNING:1\n`) : ok(`${lines.join("\n")}\n@@RUNNING:0\n`)
    } })
    const r = await h.run()
    expect(r.result.result).toBe("kept")
    expect(h.out.filter((l) => l.startsWith('{"id":"chef-question"'))).toHaveLength(1)
  })

  it("does not verify or conclude while a failed upgrade is still rolling back", async () => {
    let polls = 0
    const mid = "!! upgrade FAILED: x\n!! rolling back to the predecessor"
    const h = await harness({ ssh: (cmd) => {
      if (!cmd.includes("cat /var/log")) return undefined as unknown as Res
      polls += 1
      return polls < 3 ? ok(`${mid}\n@@RUNNING:1\n`) : ok(`${fixture("butler-upgrade-failed-rolled-back.log")}\n@@RUNNING:0\n`)
    } }, { noBaseline: true })
    const r = await h.run()
    expect(polls).toBe(3)
    expect(r.result.result).toBe("rolled_back")
    expect(r.exitCode).toBe(1)
    const verifyIdx = h.calls.findIndex((c) => c.endsWith(" verify"))
    expect(h.calls.filter((c) => c.includes("cat /var/log")).length).toBe(3)
    expect(verifyIdx).toBeGreaterThan(h.calls.map((c, i) => (c.includes("cat /var/log") ? i : -1)).pop()!)
  })

  it("reports failed when the rollback failed", async () => {
    const h = await harness({ ssh: (cmd) => (cmd.includes("cat /var/log") ? ok(`${fixture("butler-upgrade-rollback-failed.log")}\n@@RUNNING:0\n`) : (undefined as unknown as Res)) })
    expect((await h.run()).result.result).toBe("failed")
  })

  it("reports refused", async () => {
    const h = await harness({ ssh: (cmd) => (cmd.includes("cat /var/log") ? ok("\nREFUSING: no peers\n@@RUNNING:0\n") : (undefined as unknown as Res)) })
    expect((await h.run()).result.result).toBe("refused")
  })

  it("treats an exited process with no terminal line as failed", async () => {
    const h = await harness({ ssh: (cmd) => (cmd.includes("cat /var/log") ? ok(`${fixture("butler-upgrade-process-gone.log")}\n@@RUNNING:0\n`) : (undefined as unknown as Res)) })
    const r = await h.run()
    expect(r.result.result).toBe("failed")
    expect(h.out.some((l) => l.includes("without a terminal line"))).toBe(true)
  })

  it("gives a slow-starting process a few polls before judging an empty log", async () => {
    let polls = 0
    const h = await harness({ ssh: (cmd) => {
      if (!cmd.includes("cat /var/log")) return undefined as unknown as Res
      polls += 1
      return polls < 3 ? ok("@@RUNNING:0\n") : ok(`${fixture("butler-upgrade-870-gate-pass.log")}\n@@RUNNING:0\n`)
    } })
    expect((await h.run()).result.result).toBe("kept")
    const never = await harness({ ssh: (cmd) => (cmd.includes("cat /var/log") ? ok("@@RUNNING:0\n") : (undefined as unknown as Res)) })
    expect((await never.run()).result.result).toBe("failed")
  })

  it("fails closed when the log cannot be read or never finishes", async () => {
    const bad = await harness({ ssh: (cmd) => (cmd.includes("cat /var/log") ? nok("ssh down", 255) : (undefined as unknown as Res)) })
    await expect(bad.run()).rejects.toThrow(/could not read \/var\/log\/ouro-baseline-.+ on the host \(exit 255\)/)
    const slow = await harness({ ssh: (cmd) => (cmd.includes("cat /var/log") ? ok("== upgrade\n@@RUNNING:1\n") : (undefined as unknown as Res)) }, {}, { poll: 10, upgrade: 25 })
    await expect(slow.run()).rejects.toThrow(/timed out following/)
  })

  it("dry run runs only the read-only steps", async () => {
    const live = await harness(hostSays(state(`@@LIVE:${IMAGE} running/healthy`)), { dryRun: true })
    await live.run()
    expect(live.calls.some((c) => c.includes(" preflight "))).toBe(false)
    const h = await harness({}, { dryRun: true })
    const r = await h.run()
    expect(h.calls).toContain(`ssh /usr/local/bin/node /mnt/user/appdata/ouro-authority/package/deploy/unraid/sanctuary-butler-upgrade.mjs preflight ${V}`)
    expect(r).toEqual({ dryRun: true, exitCode: 0 })
    expect(h.scp).toEqual([])
    expect(h.calls.some((c) => c.includes("setsid") || c.includes("mkdir"))).toBe(false)
  })

  it("falls back to package.json: the oldest commit of the newest run carrying the version", async () => {
    const { findReleaseCommitByPackage } = await lib()
    const commits = [{ sha: "n4" }, { sha: "n3" }, {}, { sha: "n2" }, { sha: "n1" }, { sha: "n0" }]
    const versions: Record<string, string | undefined> = { n4: "9.9.9", n3: "1.0.0", n2: "1.0.0", n1: "0.9.0", n0: "1.0.0" }
    const seen: string[] = []
    const read = async (sha: string) => { seen.push(sha); return versions[sha] }
    expect(await findReleaseCommitByPackage(commits, "1.0.0", read)).toBe("n2")
    expect(seen).toEqual(["n4", "n3", "n2", "n1"])
    expect(await findReleaseCommitByPackage(commits, "2.0.0", read)).toBeUndefined()
    expect(await findReleaseCommitByPackage(commits, "1.0.0", read, 1)).toBeUndefined()
    expect(await findReleaseCommitByPackage(undefined, "1.0.0", read)).toBeUndefined()
  })

  it("an unreadable commit in the middle of the run is skipped, never ending the run", async () => {
    const { findReleaseCommitByPackage } = await lib()
    const commits = [{ sha: "a" }, { sha: "b" }, { sha: "c" }, { sha: "d" }]
    const versions: Record<string, unknown> = { a: "1.0.0", b: null, c: "1.0.0", d: "0.9.0" }
    const unreadable: string[] = []
    expect(await findReleaseCommitByPackage(commits, "1.0.0", async (sha: string) => versions[sha], 30, unreadable)).toBe("c")
    expect(unreadable).toEqual(["b"])
    expect(await findReleaseCommitByPackage([{ sha: "x" }, { sha: "y" }], "1.0.0", async () => undefined)).toBeUndefined()
  })

  it("ship uses the package.json fallback when a stale PR title hides the version", async () => {
    const stale = JSON.stringify([
      { sha: "newer", commit: { message: "Later thing (0.1.0-alpha.871) (#2)" } },
      { sha: SHA, commit: { message: "Stale title (0.1.0-alpha.868) (#1)", committer: { date: "2026-10-08T12:00:00Z" } } },
      { sha: "older", commit: { message: "Before (0.1.0-alpha.867) (#0)" } },
    ])
    const pkg = (ref: string) => (ref === "newer" || ref === SHA ? ok(JSON.stringify({ version: V })) : ref === "older" ? nok("gone") : ok("not json"))
    const h = await harness({ gh: (a) => {
      if (a[0] === "api" && a[1].includes("commits?")) return ok(stale)
      const m = /contents\/package\.json\?ref=(\S+)/.exec(a.join(" "))
      return m ? pkg(m[1]) : undefined
    } })
    await h.run()
    expect(h.out.some((l) => l.includes(`${V} is ${SHA}`))).toBe(true)
    expect(h.out.some((l) => l.includes("WARN package.json could not be read at older") && l.includes(`chose ${SHA}`))).toBe(true)
    expect(h.calls.some((c) => c.includes("contents/package.json?ref=newer"))).toBe(true)
  })

  describe("a release published with its version set at merge", () => {
    const HEAD = "1".repeat(40)
    const plain = JSON.stringify([{ sha: "f".repeat(40), commit: { message: "Something (#9)", committer: { date: "2026-10-08T12:00:00Z" } } }])
    const commitAt = (sha: string) => ok(JSON.stringify({ sha, commit: { committer: { date: "2026-10-08T12:00:00Z" } } }))
    const listsPlain = (a: string[]) => (a[0] === "api" && a[1].includes("commits?") ? ok(plain) : undefined)

    it("resolves the commit from npm's gitHead before reading any subject or package.json", async () => {
      const h = await harness({
        npm: (a) => (a.join(" ") === `view @ouro.bot/cli@${V} gitHead` ? ok(`${HEAD}\n`) : undefined),
        gh: (a) => listsPlain(a) ?? (a[1] === `repos/ourostack/ouroboros/commits/${HEAD}` ? commitAt(HEAD) : (undefined as unknown as Res)),
      })
      const r = await h.run()
      expect(r.exitCode).toBe(0)
      expect(h.out.some((l) => l.includes(`${V} is ${HEAD} (npm's gitHead)`))).toBe(true)
      expect(h.calls.some((c) => c.includes("contents/package.json?ref=f"))).toBe(false)
      expect(h.calls.some((c) => c.includes(`--commit ${HEAD}`))).toBe(true)
    })

    it("uses the merge time of a commit outside the listed 100 for the coverage-gate grace", async () => {
      const h = await harness({
        npm: (a) => (a.includes("gitHead") ? ok(`${HEAD}\n`) : undefined),
        gh: (a) => listsPlain(a) ?? (a[1] === `repos/ourostack/ouroboros/commits/${HEAD}` ? commitAt(HEAD) : a[0] === "run" ? ok("[]") : (undefined as unknown as Res)),
      })
      h.tick(20 * 60_000)
      await expect(h.run()).rejects.toThrow(/no push-triggered coverage-gate run exists for 1{40}/)
    })

    it("falls back to the v<version> tag, following an annotated tag to its commit", async () => {
      const TAG = "2".repeat(40)
      const h = await harness({
        gh: (a) => listsPlain(a)
          ?? (a[1] === `repos/ourostack/ouroboros/git/ref/tags/v${V}` ? ok(JSON.stringify({ object: { type: "tag", sha: TAG } }))
            : a[1] === `repos/ourostack/ouroboros/git/tags/${TAG}` ? ok(JSON.stringify({ object: { type: "commit", sha: HEAD } }))
              : a[1] === `repos/ourostack/ouroboros/commits/${HEAD}` ? commitAt(HEAD) : (undefined as unknown as Res)),
      })
      await h.run()
      expect(h.out.some((l) => l.includes(`${V} is ${HEAD} (tag v${V})`))).toBe(true)
    })

    it("takes a lightweight tag's commit directly", async () => {
      const h = await harness({
        gh: (a) => listsPlain(a)
          ?? (a[1] === `repos/ourostack/ouroboros/git/ref/tags/v${V}` ? ok(JSON.stringify({ object: { type: "commit", sha: HEAD } }))
            : a[1] === `repos/ourostack/ouroboros/commits/${HEAD}` ? commitAt(HEAD) : (undefined as unknown as Res)),
      })
      await h.run()
      expect(h.out.some((l) => l.includes(`${V} is ${HEAD} (tag v${V})`))).toBe(true)
    })

    it("takes a release from the Butler's own repository from its tag there, and reads everything else there too", async () => {
      const own = "0.2.0-alpha.1"
      const h = await harness({
        gh: (a) => listsPlain(a)
          ?? (a[1] === `repos/ourostack/butler/git/ref/tags/v${own}` ? ok(JSON.stringify({ object: { type: "commit", sha: HEAD } }))
            : a[1] === `repos/ourostack/butler/commits/${HEAD}` ? commitAt(HEAD) : (undefined as unknown as Res)),
      }, { version: own })
      expect((await h.run()).exitCode).toBe(0)
      expect(h.out.some((l) => l.includes(`${own} is ${HEAD} (tag v${own})`))).toBe(true)
      expect(h.calls.some((c) => c.includes("ourostack/ouroboros") || c.startsWith("npm"))).toBe(false)
      expect(h.calls.some((c) => c.includes("--repo ourostack/butler"))).toBe(true)
      expect(h.calls.some((c) => c.includes(`repos/ourostack/butler/contents/deploy/unraid/sanctuary-butler-upgrade.mjs?ref=${HEAD}`))).toBe(true)
    })

    it("says to wait for the tag when a release from the Butler's own repository has none yet", async () => {
      const h = await harness({ gh: (a) => listsPlain(a) ?? (a[1]?.includes("git/ref/tags") ? nok("Not Found") : (undefined as unknown as Res)) }, { version: "0.2.0-alpha.1" })
      await expect(h.run()).rejects.toThrow("ourostack/butler has no v0.2.0-alpha.1 tag")
      expect(h.calls.some((c) => c.includes("package.json"))).toBe(false)
    })

    it("ignores a gitHead or tag that is not a commit and goes back to the subject", async () => {
      const h = await harness({
        npm: (a) => (a.includes("gitHead") ? ok("undefined\n") : undefined),
        gh: (a) => (a[1]?.includes("git/ref/tags") ? ok("not json") : (undefined as unknown as Res)),
      })
      await h.run()
      expect(h.out.some((l) => l.includes(`${V} is ${SHA}`))).toBe(true)
    })

    it("ignores an annotated tag it cannot follow", async () => {
      const h = await harness({
        gh: (a) => (a[1]?.includes("git/ref/tags") ? ok(JSON.stringify({ object: { type: "tag", sha: "3".repeat(40) } })) : (undefined as unknown as Res)),
      })
      await h.run()
      expect(h.out.some((l) => l.includes(`${V} is ${SHA}`))).toBe(true)
    })
  })

  it("warns about unreadable commits even when the fallback finds nothing", async () => {
    const h = await harness({ gh: (a) => {
      if (a[0] === "api" && a[1].includes("commits?")) return ok(JSON.stringify([{ sha: "z1", commit: { message: "x" } }]))
      return a.join(" ").includes("package.json") ? nok("gone") : (undefined as unknown as Res)
    } })
    await expect(h.run()).rejects.toThrow(/no commit on main names/)
    expect(h.out.some((l) => l.includes("WARN package.json could not be read at z1") && !l.includes("chose"))).toBe(true)
  })

  it("stops when no commit names the release", async () => {
    const h = await harness({ gh: (a) => (a[1]?.includes("commits?") ? ok("[]") : (undefined as unknown as Res)) })
    await expect(h.run()).rejects.toThrow(/no commit on main names.*neither npm.s gitHead nor the v.* tag exists yet.*wait for that job/)
  })

  it("fails on gh errors and a failed coverage-gate", async () => {
    const e = await harness({ gh: (a) => (a[0] === "api" ? nok("api down") : (undefined as unknown as Res)) })
    await expect(e.run()).rejects.toThrow(/listing main commits failed \(exit 1\): api down/)
    const f = await harness({ gh: (a) => (a[0] === "run" ? ok(JSON.stringify([{ status: "completed", conclusion: "failure" }])) : (undefined as unknown as Res)) })
    await expect(f.run()).rejects.toThrow(/coverage-gate failed on abc123/)
  })

  it("only counts push-event coverage-gate runs and fails fast when none appears within 10 minutes", async () => {
    const h = await harness()
    await h.run()
    expect(h.calls.find((c) => c.startsWith("gh run list"))).toContain("--event push")
    const waiting = await harness({ gh: (a) => (a[0] === "run" ? ok("[]") : (undefined as unknown as Res)) }, {}, { poll: 4 * 60_000 })
    await expect(waiting.run()).rejects.toThrow(/no push-triggered coverage-gate run exists for abc123 1[0-9] minutes after the merge.*never publish.*alpha\.870.*workflow_dispatch/)
  })

  it("keeps waiting when the merge commit has no readable date", async () => {
    let n = 0
    const h = await harness({ gh: (a) => {
      if (a[0] === "api" && a[1].includes("commits?")) return ok(JSON.stringify([{ sha: SHA, commit: { message: `Thing (${V})`, committer: { date: "garbage" } } }]))
      if (a[0] === "run") return ok(++n < 3 ? "[]" : JSON.stringify([{ status: "completed", conclusion: "success" }]))
      return undefined as unknown as Res
    } })
    await h.run()
    expect(n).toBe(3)
  })

  it("polls a pending coverage-gate and times out", async () => {
    let n = 0
    const h = await harness({ gh: (a) => (a[0] === "run" ? ok(JSON.stringify(++n < 3 ? [{ status: "in_progress", conclusion: "" }] : [{ status: "completed", conclusion: "success" }])) : (undefined as unknown as Res)) })
    await h.run()
    expect(n).toBe(3)
    const t = await harness({ gh: (a) => (a[0] === "run" ? ok("[]") : (undefined as unknown as Res)) }, {}, { poll: 10, coverage: 25 })
    await expect(t.run()).rejects.toThrow(/timed out waiting for coverage-gate/)
  })

  it("waits on the image itself and times out if it never appears", async () => {
    let n = 0
    const h = await harness({ ssh: (cmd) => (cmd.includes("manifest inspect") ? (++n < 3 ? nok("", 1) : ok()) : (undefined as unknown as Res)) })
    await h.run()
    expect(n).toBe(3)
    const t = await harness({ ssh: (cmd) => (cmd.includes("manifest inspect") ? nok("", 1) : (undefined as unknown as Res)) }, {}, { poll: 10, image: 25 })
    await expect(t.run()).rejects.toThrow(/timed out waiting for ghcr.io/)
  })

  it("fails closed on folder, fetch and copy errors", async () => {
    const a = await harness({ ssh: (cmd) => (cmd.includes("mkdir") ? nok("ro fs") : (undefined as unknown as Res)) })
    await expect(a.run()).rejects.toThrow(/making the release's script folder failed/)
    const b = await harness({ gh: (a2) => (a2.includes("Accept: application/vnd.github.raw") ? nok("404") : (undefined as unknown as Res)) })
    await expect(b.run()).rejects.toThrow(/fetching deploy\/unraid\/sanctuary-butler-upgrade.mjs at abc123 failed/)
  })

  it("refuses before the gate while eval containers run, changing nothing", async () => {
    const h = await harness({ ssh: (cmd) => (cmd.includes("name=^ouro-eval-") ? ok("ouro-eval-8318ca89-agent\nouro-eval-8318ca89-household\n") : (undefined as unknown as Res)) })
    await expect(h.run()).rejects.toThrow(/eval containers are running on sanctuary before the gate \(ouro-eval-8318ca89-agent, ouro-eval-8318ca89-household\)/)
    expect(h.calls.some((c) => c.includes(" upgrade ") || c.includes(" run >"))).toBe(false)
  })

  it("finds eval containers by their ouro.eval label as well as by the old ouro-eval- names", async () => {
    const { EVAL_CONTAINERS_PROBE } = await lib()
    expect(EVAL_CONTAINERS_PROBE).toBe("docker ps --filter label=ouro.eval=1 --format '{{.Names}}' && docker ps --filter name=^ouro-eval- --format '{{.Names}}'")
    const h = await harness({ ssh: (cmd) => (cmd.includes("label=ouro.eval=1") ? ok("eval-sandbox-0a1b2c3d-agent\n") : (undefined as unknown as Res)) })
    await expect(h.run()).rejects.toThrow(/eval containers are running on sanctuary before the gate \(eval-sandbox-0a1b2c3d-agent\)/)
  })

  it("checks again right before the upgrade, because an eval can start during the gate", async () => {
    let probes = 0
    const h = await harness({ ssh: (cmd) => (cmd.includes("name=^ouro-eval-") ? (probes++ === 0 ? ok() : ok("ouro-eval-1daaed8f-household\n")) : (undefined as unknown as Res)) })
    await expect(h.run()).rejects.toThrow(/before the upgrade \(ouro-eval-1daaed8f-household\)/)
    expect(h.calls.some((c) => c.includes(" upgrade 0."))).toBe(false)
  })

  it("refuses when the eval-container listing fails", async () => {
    const h = await harness({ ssh: (cmd) => (cmd.includes("name=^ouro-eval-") ? { code: 255, stdout: "", stderr: "ssh: connection reset" } : (undefined as unknown as Res)) })
    await expect(h.run()).rejects.toThrow(/couldn't list eval containers before the gate \(ssh: connection reset\)/)
    const silent = await harness({ ssh: (cmd) => (cmd.includes("name=^ouro-eval-") ? { code: 1, stdout: "", stderr: "" } : (undefined as unknown as Res)) })
    await expect(silent.run()).rejects.toThrow(/couldn't list eval containers before the gate \(exit 1\)/)
  })

  it("stops on a red or unreadable preflight and on a start failure", async () => {
    const red = await harness({ ssh: (cmd) => (cmd.includes(" preflight ") ? { code: 1, stdout: "PREFLIGHT RED — 1 blocker(s)\n", stderr: "" } : (undefined as unknown as Res)) })
    await expect(red.run()).rejects.toThrow(/preflight is not green/)
    const odd = await harness({ ssh: (cmd) => (cmd.includes(" preflight ") ? ok("nothing\n") : (undefined as unknown as Res)) })
    await expect(odd.run()).rejects.toThrow(/preflight is not green/)
    const start = await harness({ ssh: (cmd) => (cmd.includes("setsid nohup") ? nok("no setsid") : (undefined as unknown as Res)) })
    await expect(start.run()).rejects.toThrow(/starting the upgrade failed/)
  })

  it("reports the stderr tail when a failure has no stdout", async () => {
    const h = await harness({ gh: (a) => (a[0] === "api" ? { code: 2, stdout: "out text", stderr: "" } : (undefined as unknown as Res)) })
    await expect(h.run()).rejects.toThrow(/out text/)
  })
})

describe("butler-ship live baseline (2026-10-25: live 911 failed its own gate)", () => {
  const line = (id: string, status: string) => JSON.stringify({ id, status, checks: [] })
  const liveLog = ["replay window open", line("chef-question", "pass"), line("failure-report", "fail"), line("stall-kept", "skipped"), JSON.stringify({ summary: { ok: false, passed: 1, skipped: 1, failed: ["failure-report"] } }), "replay window closed"].join("\n")
  const upgradeLog = (rows: string[], terminal: string) => ["== replay gate", ...rows, terminal].join("\n")
  const kept = upgradeLog([line("chef-question", "pass"), line("failure-report", "failing-on-live-too"), line("stall-kept", "pass"), line("request-status", "pass"), "FAILING ON LIVE TOO (does not block; the live version fails these as well): failure-report"], "GATE PASS")
  const rolled = upgradeLog([line("chef-question", "fail"), line("failure-report", "failing-on-live-too")], "GATE FAIL — ROLLED BACK to ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.911")
  const withBaseline = (upgrade: string, live = liveLog, polls = { n: 0 }) => ({ ssh: (cmd: string) => {
    if (cmd.includes("sanctuary-replay-gate.mjs run")) return ok("started\n")
    if (cmd.includes("cat /var/log/ouro-baseline-")) { polls.n += 1; return ok(`${live}\n@@RUNNING:${polls.n < 2 ? 1 : 0}\n`) }
    if (cmd.includes("cat /var/log/ouro-upgrade-")) return ok(`${upgrade}\n@@RUNNING:0\n`)
    return undefined as unknown as Res
  } })

  it("compares each case on live and on the candidate", async () => {
    const { compareCases, formatComparison } = await lib()
    const rows = compareCases([{ id: "a", status: "pass" }, { id: "b", status: "fail" }, { id: "gone", status: "pass" }, { raw: "x" }], [{ id: "a", status: "fail" }, { id: "b", status: "failing-on-live-too" }, { id: "c", status: "warn" }, { id: "d", status: "pass" }])
    expect(rows).toEqual([
      { id: "a", live: "pass", candidate: "fail", verdict: "blocks" },
      { id: "b", live: "fail", candidate: "failing-on-live-too", verdict: "failing on live too" },
      { id: "c", live: "not run", candidate: "warn", verdict: "warn" },
      { id: "d", live: "not run", candidate: "pass", verdict: "pass" },
      { id: "gone", live: "pass", candidate: "not run", verdict: "not run" },
    ])
    expect(compareCases(undefined, null)).toEqual([])
    const table = formatComparison(rows)
    expect(table[0]).toMatch(/^ {2}case\s+live\s+candidate\s+verdict$/)
    expect(table[1]).toMatch(/^ {2}a\s+pass\s+fail\s+BLOCKS$/)
    expect(table[2]).toContain("FAILING ON LIVE TOO (does not block)")
  })

  it("runs the release's gate against the live version before upgrading and hands its log to the upgrade", async () => {
    const h = await harness(withBaseline(kept))
    const r = await h.run()
    expect(r.exitCode).toBe(0)
    const live = h.calls.find((c) => c.includes("sanctuary-replay-gate.mjs run"))!
    expect(live).toBe(`ssh setsid nohup timeout -s KILL 5700 /usr/local/bin/node /tmp/ouro-ship-${V}/sanctuary-replay-gate.mjs run > ${r.result.baseline.log} 2>&1 < /dev/null & echo started`)
    const upgrade = h.calls.findIndex((c) => c.includes("butler-upgrade.mjs upgrade"))
    expect(h.calls[upgrade]).toContain(`OURO_REPLAY_BASELINE=${r.result.baseline.log} setsid nohup /usr/local/bin/node /tmp/ouro-ship-${V}/sanctuary-butler-upgrade.mjs upgrade ${V} >`)
    expect(upgrade).toBeGreaterThan(h.calls.map((c, i) => (c.includes("cat /var/log/ouro-baseline-") ? i : -1)).pop()!)
    expect(h.out.filter((l) => l.startsWith('  live {"id":"failure-report"'))).toHaveLength(1)
    expect(h.out.some((l) => l.includes("1 of 3 cases fail on the live version too"))).toBe(true)
    expect(h.out.some((l) => l.startsWith("FAILING ON LIVE TOO"))).toBe(true)
    expect(h.out.some((l) => /^ {2}failure-report\s+fail\s+failing-on-live-too\s+FAILING ON LIVE TOO \(does not block\)$/.test(l))).toBe(true)
    expect(r.result.baseline).toEqual({ log: expect.stringContaining(`/var/log/ouro-baseline-${V}.`), summary: { ok: false, passed: 1, skipped: 1, failed: ["failure-report"] }, cases: [{ id: "chef-question", status: "pass" }, { id: "failure-report", status: "fail" }, { id: "stall-kept", status: "skipped" }] })
    expect(r.result.comparison).toEqual([
      { id: "chef-question", live: "pass", candidate: "pass", verdict: "pass" },
      { id: "failure-report", live: "fail", candidate: "failing-on-live-too", verdict: "failing on live too" },
      { id: "stall-kept", live: "skipped", candidate: "pass", verdict: "pass" },
      { id: "request-status", live: "not run", candidate: "pass", verdict: "pass" },
    ])
    expect(JSON.parse(h.out.at(-1)!).comparison).toHaveLength(4)
  })

  it("still rolls back on a case that passed on live and fails on the candidate, and shows why", async () => {
    const h = await harness(withBaseline(rolled))
    const r = await h.run()
    expect(r.exitCode).toBe(1)
    expect(r.result.result).toBe("rolled_back")
    expect(r.result.comparison[0]).toEqual({ id: "chef-question", live: "pass", candidate: "fail", verdict: "blocks" })
    expect(h.out.some((l) => /^ {2}chef-question\s+pass\s+fail\s+BLOCKS$/.test(l))).toBe(true)
  })

  it("keeps the gate strict when the live run gives no usable results", async () => {
    const empty = await harness(withBaseline(kept, "replay gate could not run: the Butler's A2A card did not answer"))
    const r = await empty.run()
    expect(empty.calls.find((c) => c.includes("butler-upgrade.mjs upgrade"))).not.toContain("OURO_REPLAY_BASELINE")
    expect(empty.out.some((l) => l.includes("WARN no live baseline (the live run wrote no case results") && l.includes("every gate failure will block"))).toBe(true)
    expect(r.result.baseline).toEqual({ skipped: expect.stringContaining(`the live run wrote no case results to /var/log/ouro-baseline-${V}.`) })
    expect(r.result).not.toHaveProperty("comparison")
    const unstarted = await harness({ ssh: (cmd) => (cmd.includes("sanctuary-replay-gate.mjs run") ? nok("no timeout binary", 127) : (undefined as unknown as Res)) })
    expect((await unstarted.run()).result.baseline).toEqual({ skipped: "the live run did not start (exit 127)" })
  })

  it("never starts the upgrade beside a live run it cannot see the end of", async () => {
    const blind = await harness({ ssh: (cmd) => (cmd.includes("sanctuary-replay-gate.mjs run") ? ok("started\n") : cmd.includes("cat /var/log/ouro-baseline-") ? nok("ssh down", 255) : (undefined as unknown as Res)) })
    await expect(blind.run()).rejects.toThrow(/could not read \/var\/log\/ouro-baseline-.* may still be running/)
    expect(blind.calls.some((c) => c.includes("butler-upgrade.mjs upgrade"))).toBe(false)
    const slow = await harness({ ssh: (cmd) => (cmd.includes("sanctuary-replay-gate.mjs run") ? ok("started\n") : cmd.includes("cat /var/log/ouro-baseline-") ? ok("@@RUNNING:1\n") : (undefined as unknown as Res)) }, {}, { poll: 10, baseline: 25 })
    await expect(slow.run()).rejects.toThrow(/timed out following \/var\/log\/ouro-baseline-/)
    expect(slow.calls.some((c) => c.includes("butler-upgrade.mjs upgrade"))).toBe(false)
  })

  it("skips the live run with --no-baseline, with --no-gate and in a dry run", async () => {
    for (const [opts, skipped] of [[{ noBaseline: true }, "--no-baseline"], [{ noGate: true }, "--no-gate"]] as const) {
      const h = await harness(withBaseline(kept), opts)
      const r = await h.run()
      expect(h.calls.some((c) => c.includes("sanctuary-replay-gate.mjs run"))).toBe(false)
      expect(h.calls.find((c) => c.includes("butler-upgrade.mjs upgrade"))).not.toContain("OURO_REPLAY_BASELINE")
      expect(r.result.baseline).toEqual({ skipped })
    }
    const dry = await harness(withBaseline(kept), { dryRun: true })
    await dry.run()
    expect(dry.calls.some((c) => c.includes("sanctuary-replay-gate.mjs run"))).toBe(false)
  })

  it("reports a missing baseline in the result built without one", async () => {
    const { buildResult } = await lib()
    expect(buildResult({ version: "v", terminal: "failed", log: "/l", logText: "", verifyText: "", verifyCode: 1 }).result.baseline).toEqual({ skipped: "not run" })
  })
})

describe("butler-ship CLI", () => {
  const baseDeps = (over: Record<string, unknown> = {}) => ({
    gh: async () => ok(),
    ssh: async () => ok(),
    scp: async () => ok(),
    writeTemp: () => "/tmp/x",
    sleep: async () => undefined,
    now: () => 0,
    log: () => undefined,
    ...over,
  })

  it("returns 2 on bad args", async () => {
    const { main } = await cli()
    const err = console.error
    const lines: string[] = []
    console.error = (m: string) => lines.push(m)
    try { expect(await main([], {}, baseDeps())).toBe(2) } finally { console.error = err }
    expect(lines.join("")).toMatch(/semver/)
  })

  it("turns a ShipError into a failed JSON line and exit 1, and rethrows others", async () => {
    const { main } = await cli()
    const logs: string[] = []
    const log = console.log
    const err = console.error
    console.log = (m: string) => logs.push(m)
    console.error = () => undefined
    try {
      expect(await main(["0.1.0-alpha.870"], {}, baseDeps({ gh: async () => ok("[]") }))).toBe(1)
      await expect(main(["0.1.0-alpha.870"], {}, baseDeps({ gh: async () => ok("not json") }))).rejects.toThrow()
    } finally { console.log = log; console.error = err }
    expect(JSON.parse(logs[0])).toMatchObject({ version: "0.1.0-alpha.870", result: "failed" })
  })

  it("returns the ship exit code on success", async () => {
    const { main } = await cli()
    const dry = await main(["0.1.0-alpha.870", "--dry-run"], {}, baseDeps({
      gh: async (a: string[]) => (a[0] === "api" ? ok(JSON.stringify([{ sha: "s", commit: { message: "x (0.1.0-alpha.870)" } }])) : ok(JSON.stringify([{ status: "completed", conclusion: "success" }]))),
      ssh: async (_h: string, cmd: string) => (cmd.includes("preflight") ? ok("PREFLIGHT GREEN\n") : cmd.includes("@@CUTOVER") ? ok("@@CUTOVER:0\n") : cmd.includes("@@LIVE") ? state(`@@LIVE:${LIVE} running/healthy`) : ok()),
    }))
    expect(dry).toBe(0)
  })

  it("wires real deps without running anything", async () => {
    const { realDeps } = await cli()
    const d = realDeps()
    const p = d.writeTemp("f.txt", "hi")
    expect(readFileSync(p, "utf8")).toBe("hi")
    expect(d.now()).toBeGreaterThan(0)
    await d.sleep(1)
    const g = d.gh(["--version"])
    expect(typeof g.code).toBe("number")
    const n = d.npm(["--version"])
    expect(typeof n.code).toBe("number")
  }, 30_000)
})

describe("butler-ship after the bundle sync cutover", () => {
  const MARKER = "/mnt/user/appdata/ouro-butler/bundle-backup/cutover-done"
  const APPLYING = "/mnt/user/appdata/ouro-butler/bundle-backup/cutover-applying"
  const INCOMPLETE = "/mnt/user/appdata/ouro-butler/bundle-backup/cutover-ROLLBACK-INCOMPLETE"
  const cutoverDone = (cmd: string) => (cmd.includes("@@CUTOVER") ? ok("@@CUTOVER:1\n") : (undefined as unknown as Res))
  const releasePackage = (res: Res) => (a: string[]) => (a.join(" ").includes(`contents/package.json?ref=${SHA}`) ? res : (undefined as unknown as Res))
  const versioned = (version: string) => releasePackage(ok(JSON.stringify({ name: "@ouro.bot/cli", version })))

  it("checks the host's cutover marker right after resolving the release, and ships normally without it", async () => {
    const h = await harness()
    const r = await h.run()
    expect(r.exitCode).toBe(0)
    const probe = h.calls.findIndex((c) => c.startsWith("ssh ") && c.includes("@@CUTOVER"))
    expect(h.calls[probe]).toBe(`ssh for f in ${APPLYING} ${INCOMPLETE}; do [ -e "$f" ] && echo "@@CUTOVER-UNFINISHED:$f"; done; [ -e ${MARKER} ] && echo @@CUTOVER:1 || echo @@CUTOVER:0`)
    expect(probe).toBeGreaterThan(h.calls.findIndex((c) => c.includes("commits?")))
    expect(probe).toBeLessThan(h.calls.findIndex((c) => c.startsWith("gh run list")))
    expect(h.calls.some((c) => c.includes(`contents/package.json?ref=${SHA}`))).toBe(false)
  })

  it("keys on a first sync release above the last release known to ship without it, and no newer than package.json", async () => {
    const { BUNDLE_SYNC_FIRST_RELEASE } = await lib()
    const semver = (await import("semver")).default
    const LAST_KNOWN_WITHOUT_SYNC = "0.1.0-alpha.990"
    expect(semver.gt(BUNDLE_SYNC_FIRST_RELEASE, LAST_KNOWN_WITHOUT_SYNC)).toBe(true)
    const packageVersion = JSON.parse(readFileSync("package.json", "utf8")).version as string
    // A branch cut before main reached alpha.990 still carries an older package.json; the release bump sets both.
    if (semver.gt(packageVersion, LAST_KNOWN_WITHOUT_SYNC)) expect(semver.lte(BUNDLE_SYNC_FIRST_RELEASE, packageVersion)).toBe(true)
    else expect(BUNDLE_SYNC_FIRST_RELEASE).toBe("0.1.0-alpha.991")
  })

  it.each(["0.1.0-alpha.991", "0.1.0-alpha.1200", "0.1.0"])("ships release %s, the first sync release or later, after the cutover", async (version) => {
    const h = await harness({ ssh: cutoverDone, gh: versioned(version) }, { version })
    const r = await h.run()
    expect(r.exitCode).toBe(0)
  })

  it("decides from the version being shipped, not package.json, which on main keeps the last version set by hand", async () => {
    const refused = await harness({ ssh: cutoverDone, gh: versioned("0.1.0-alpha.1388") })
    await expect(refused.run()).rejects.toThrow(`${V} has no git in its image`)
    const head = "1".repeat(40)
    const shipped = await harness({
      ssh: cutoverDone,
      npm: (a) => (a.includes("gitHead") ? ok(`${head}\n`) : undefined),
      gh: (a) => (a[1] === `repos/ourostack/ouroboros/commits/${head}` ? ok(JSON.stringify({ sha: head, commit: { committer: { date: "2026-10-08T12:00:00Z" } } })) : versioned("0.1.0-alpha.870")(a)),
    }, { version: "0.1.0-alpha.1400" })
    expect((await shipped.run()).exitCode).toBe(0)
  })

  it("ships a later release whose tree no longer has deploy/unraid/github_known_hosts", async () => {
    const h = await harness({ ssh: cutoverDone, gh: (a) => a.join(" ").includes("github_known_hosts") ? nok("gh: Not Found (HTTP 404)") : versioned("0.1.0-alpha.1500")(a) }, { version: "0.1.0-alpha.1500" })
    expect((await h.run()).exitCode).toBe(0)
    expect(h.calls.some((c) => c.includes("github_known_hosts"))).toBe(false)
  })

  it.each([
    [false, "0.1.0-alpha.990"],
    [true, "0.1.0-alpha.990"],
    [false, "0.1.0-alpha.989"],
    [false, "0.1.0-alpha.988"],
    [false, "0.1.0-alpha.987"],
    [false, "0.1.0-alpha.986"],
    [false, "0.1.0-alpha.870"],
    [false, "0.1.0-alpha.99"],
  ])("refuses a release without bundle sync after the cutover and names the rollback first (dry run: %s, version %s)", async (dryRun, version) => {
    const h = await harness({ ssh: cutoverDone, gh: versioned(version) }, { dryRun, version })
    const refusal = h.run()
    await expect(refusal).rejects.toThrow(`${version} has no git in its image, and this host's bundle has already moved to bundle sync (${MARKER}). First run sanctuary-sync-cutover.sh --rollback on the host, then ship ${version}.`)
    expect(h.calls.some((c) => c.startsWith("gh run list") || c.includes("manifest inspect") || c.includes(" preflight ") || c.includes("upgrade "))).toBe(false)
    expect(h.scp).toEqual([])
  })

  it.each([
    ["an apply is running", (m: string) => `@@CUTOVER-UNFINISHED:${APPLYING}\n${m}`, () => APPLYING],
    ["a rollback did not finish", (m: string) => `@@CUTOVER-UNFINISHED:${INCOMPLETE}\n${m}`, () => INCOMPLETE],
    ["both files exist", (m: string) => `@@CUTOVER-UNFINISHED:${APPLYING}\n@@CUTOVER-UNFINISHED:${INCOMPLETE}\n${m}`, () => `${APPLYING} and ${INCOMPLETE}`],
  ])("refuses to ship while %s, naming the file, whatever the marker says", async (_name, out, named) => {
    for (const marker of ["@@CUTOVER:0\n", "@@CUTOVER:1\n"]) {
      const h = await harness({ ssh: (cmd) => (cmd.includes("@@CUTOVER") ? ok(out(marker)) : (undefined as unknown as Res)), gh: versioned("0.1.0-alpha.1200") })
      await expect(h.run()).rejects.toThrow(`${named()} exists on the host, so a bundle sync cutover is still applying or its rollback did not finish. Let it finish (or run sanctuary-sync-cutover.sh --rollback again) until that file is gone, then ship ${V}.`)
      expect(h.calls.some((c) => c.startsWith("gh run list") || c.includes("upgrade "))).toBe(false)
      expect(h.scp).toEqual([])
    }
  })

  it.each([
    ["the probe fails", nok("ssh: connect to host sanctuary port 22: Connection refused", 255), "exit 255"],
    ["the probe prints no marker", ok("weird\n"), "exit 0"],
  ])("stops when %s", async (_name, res, exit) => {
    const h = await harness({ ssh: (cmd) => (cmd.includes("@@CUTOVER") ? res : (undefined as unknown as Res)) })
    await expect(h.run()).rejects.toThrow(`could not check ${MARKER} on the host (${exit})`)
    expect(h.calls.some((c) => c.startsWith("gh run list"))).toBe(false)
  })
})
