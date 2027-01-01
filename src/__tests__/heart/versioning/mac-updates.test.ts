import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it } from "vitest"
import { macUpdates as macUpdatesAt, renderMacUpdates } from "../../../heart/versioning/mac-updates"

describe("what keeps ouro up to date on a Mac", () => {
  let home: string
  let v1JobLoaded: boolean
  const macUpdates = (at: string) => macUpdatesAt(at, () => v1JobLoaded)
  beforeEach(() => { v1JobLoaded = false; home = fs.mkdtempSync(path.join(os.tmpdir(), "mac-updates-")) })
  afterEach(() => { fs.rmSync(home, { recursive: true, force: true }) })

  const bundle = (name: string, agent: string, engine?: string): void => {
    const root = path.join(home, "AgentBundles", `${name}.ouro`)
    fs.mkdirSync(root, { recursive: true })
    fs.writeFileSync(path.join(root, "agent.json"), agent)
    fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify(engine ? { engine } : {}))
  }
  const v1Job = (): void => {
    const dir = path.join(home, "Library", "LaunchAgents")
    fs.mkdirSync(dir, { recursive: true })
    fs.writeFileSync(path.join(dir, "bot.ouro.updater.plist"), "")
  }

  const ouroV2Ran = (hoursAgo: number, did: object = {}): void => {
    fs.mkdirSync(path.join(home, ".ouro-cli"), { recursive: true })
    fs.writeFileSync(path.join(home, ".ouro-cli", "auto-update-ouro.json"), JSON.stringify({ at_ms: Date.now() - hoursAgo * 3_600_000, ok: true, says: "current", unreachable: 0, held: null, ...did }))
  }

  it("is ouro-v2's job when every agent runs there and v1's job isn't installed", () => {
    bundle("slugger", "{}", "rust-v2")
    bundle("boss", JSON.stringify({ autoUpdate: true }), "rust-v2")
    ouroV2Ran(1)
    expect(macUpdates(home)).toEqual({ by: "ouro-v2", works: true })
    expect(renderMacUpdates(macUpdates(home))).toContain("on (no agent here uses v1's daemon")
    v1Job()
    expect(macUpdates(home)).toEqual({ by: "ouro-v2", works: true })
  })

  it("isn't called on when ouro-v2's job has not run lately", () => {
    bundle("slugger", "{}", "rust-v2")
    for (const ran of [() => {}, () => ouroV2Ran(97)]) {
      ran()
      expect(macUpdates(home)).toEqual({ by: "ouro-v2", works: false })
      expect(renderMacUpdates(macUpdates(home))).toMatch(/not seen working .*`ouro update` updates both now/)
    }
    // v1's job on disk but not in launchd updates nothing.
    v1Job()
    expect(macUpdates(home)).toEqual({ by: "ouro-v2", works: false })
    v1JobLoaded = true
    expect(macUpdates(home)).toEqual({ by: "updater" })
    expect(renderMacUpdates(macUpdates(home))).toContain("on (the bot.ouro.updater launchd job")
  })

  it("says what ouro-v2's job ran into", () => {
    bundle("slugger", "{}", "rust-v2")
    ouroV2Ran(1, { ok: false, says: "it needs Node 22 or newer" })
    expect(macUpdates(home)).toEqual({ by: "ouro-v2", works: false, lastRun: "it needs Node 22 or newer" })
    expect(renderMacUpdates(macUpdates(home))).toContain("not working (ouro-v2's hourly update job updates `ouro` here; its last run said: it needs Node 22 or newer")
    ouroV2Ran(1, { held: "boss", says: "`autoUpdate` is off for boss" })
    expect(macUpdates(home)).toEqual({ by: "ouro-v2", works: false, lastRun: "`autoUpdate` is off for boss" })
    ouroV2Ran(1, { ok: false, says: "unreachable", unreachable: 2 })
    expect(macUpdates(home)).toEqual({ by: "ouro-v2", works: true })
    ouroV2Ran(1, { ok: false, says: "unreachable", unreachable: 3 })
    expect(macUpdates(home)).toMatchObject({ works: false })
  })

  it("is held by one agent with autoUpdate off, whichever job there is", () => {
    bundle("boss", "{}", "rust-v2")
    bundle("slugger", JSON.stringify({ autoUpdate: false }), "rust-v2")
    expect(macUpdates(home)).toEqual({ by: "held", heldBy: "slugger" })
    v1Job()
    expect(macUpdates(home)).toEqual({ by: "held", heldBy: "slugger" })
    expect(renderMacUpdates(macUpdates(home))).toContain("off (`autoUpdate` is off in slugger's agent.json")
    bundle("slugger", "not json", "rust-v2")
    expect(macUpdates(home)).toEqual({ by: "held", heldBy: "slugger" })
  })

  it("agrees with doctor's timeout threshold and does not promise to install a rejected release", () => {
    bundle("slugger", "{}", "rust-v2")
    for (const [check_timeouts, works] of [[1, true], [2, true], [3, false]] as const) {
      ouroV2Ran(1, { ok: false, says: "check-timed-out: --version timed out", check_timeouts })
      expect(macUpdates(home)).toMatchObject({ by: "ouro-v2", works })
    }
    ouroV2Ran(1, { ok: false, says: "rejected: latest b failed its checks on this machine earlier; staying on a until a newer release ships" })
    const message = renderMacUpdates(macUpdates(home))
    expect(message).toContain("until a newer release")
    expect(message).not.toContain("updates it now")
  })

  it("reads older install counts and the combined slow streak from doctor", () => {
    bundle("slugger", "{}", "rust-v2")
    ouroV2Ran(1, { ok: false, says: "install-timed-out: every source timed out", install_timeouts: 2 })
    expect(macUpdates(home)).toMatchObject({ by: "ouro-v2", works: true })
    for (const [unreachable, works] of [[1, true], [2, true], [3, false]] as const) {
      ouroV2Ran(1, { ok: false, says: "`ouro self-update` was stopped after 45 min", unreachable })
      expect(macUpdates(home)).toMatchObject({ by: "ouro-v2", works })
    }
  })

  it("is v1's alone on a Mac with a v1 agent, or none", () => {
    expect(macUpdates(home)).toEqual({ by: "nothing" })
    bundle("slugger", JSON.stringify({ autoUpdate: false }), "rust-v2")
    bundle("butler", JSON.stringify({ senses: { teams: { enabled: true } } }))
    expect(macUpdates(home)).toEqual({ by: "nothing" })
    expect(renderMacUpdates(macUpdates(home))).toContain("turn on with `ouro update`")
    v1Job()
    expect(macUpdates(home)).toEqual({ by: "updater" })
  })
})
