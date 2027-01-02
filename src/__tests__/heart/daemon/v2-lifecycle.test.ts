import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const updateHooks = vi.hoisted(() => ({ applyPendingUpdates: vi.fn() }))
vi.mock("../../../heart/versioning/update-hooks", async (original) => ({ ...await original<object>(), ...updateHooks }))

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { captureV2Command, type V2Answer } from "../../../heart/daemon/v2-daemon"

const V1 = { version: 2, enabled: true, sync: { enabled: true } }
const V2 = {
  version: 2,
  enabled: true,
  outward: { provider: "anthropic", model: "m" },
  inner: { provider: "anthropic", model: "m" },
  providerFallback: { outward: [], inner: [] },
}
type State = "live" | "stopped" | "cloned"

const homes: string[] = []
let home = ""
let bundlesRoot = ""

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-lifecycle-"))
  homes.push(home)
  bundlesRoot = path.join(home, "AgentBundles")
  vi.stubEnv("OURO_UNATTENDED", undefined)
  updateHooks.applyPendingUpdates.mockReset().mockRejectedValue(new Error("went on to v1"))
})
afterEach(() => {
  vi.unstubAllEnvs()
  for (const dir of homes.splice(0)) fs.rmSync(dir, { recursive: true, force: true })
})

function bundle(name: string, agentJson: unknown): string {
  const root = path.join(bundlesRoot, `${name}.ouro`)
  fs.mkdirSync(root, { recursive: true })
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify(agentJson))
  return root
}

function v2Agent(name: string, state: State, extra: object = {}): string {
  const root = bundle(name, { ...V2, ...extra })
  if (state === "cloned") return root
  fs.mkdirSync(path.join(root, "state"))
  fs.writeFileSync(path.join(root, "state", "ouro.db"), "")
  if (state === "live") fs.writeFileSync(path.join(root, "state", "daemon.json"), JSON.stringify({ pid: process.pid }))
  return root
}

function ok(stdout: string): V2Answer {
  return { exitCode: 0, stdout, stderr: "" }
}

/** Every step past `ouro` itself is a stand-in, and `answers` says what ouro-v2 answers per "<verb> <agent>". */
function cli(answers: Record<string, V2Answer | null> = {}, v1Alive = false) {
  const asked: string[] = []
  const deps = {
    socketPath: path.join(home, "daemon.sock"),
    healthFilePath: path.join(home, "health.json"),
    bundlesRoot,
    homeDir: home,
    sendCommand: vi.fn(async (_socket: string, command: { kind: string }) => {
      if (!v1Alive) throw Object.assign(new Error("connect ENOENT"), { code: "ENOENT" })
      return { ok: true, summary: `v1 answered ${command.kind}` }
    }),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => v1Alive),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => ""),
    checkForCliUpdate: vi.fn(async () => ({ available: false, latestVersion: "0.1.0-alpha.1" })),
    setExitCode: vi.fn(),
    captureV2Command: vi.fn(async (args: string[]) => {
      const verb = `${args[0]} ${path.basename(args.at(-1)!, ".ouro")}`
      asked.push(args.includes("--json") ? `${verb} --json` : verb)
      return verb in answers ? answers[verb]! : ok(`${verb}: done\n`)
    }),
  } as unknown as OuroCliDeps & { setExitCode: ReturnType<typeof vi.fn>; startDaemonProcess: ReturnType<typeof vi.fn>; sendCommand: ReturnType<typeof vi.fn>; writeStdout: ReturnType<typeof vi.fn>; promptInput?: unknown; canAskPerson?: unknown }
  return { deps, asked }
}

const TIMED_OUT: V2Answer = { exitCode: null, stdout: "", stderr: "" }

describe("ouro up", () => {
  it("names ouro commands in a failed start's guidance", async () => {
    v2Agent("ada", "stopped")
    for (const which of ["--agent ada", "--bundle /b/ada.ouro"]) {
      const { deps } = cli({ "up ada": { exitCode: 1, stdout: "", stderr: `up failed: daemon did not report healthy on loopback within 30s. Fix: run \`ouro-v2 doctor --bundle /b/ada.ouro --json\` or \`ouro-v2 up ${which} --foreground\` to inspect startup.\n` } })
      const result = await runOuroCli(["up"], { ...deps, isTTY: false })
      expect(result).toContain("Fix: run `ouro doctor --agent ada` to see why.")
    }
  })

  it("points to a check that shows ouro-v2's own words when it said nothing", async () => {
    v2Agent("ada", "stopped")
    const { deps } = cli({ "up ada": TIMED_OUT })
    expect(await runOuroCli(["up"], { ...deps, isTTY: false })).toContain("whether ada runs is unknown. See how it is: ouro doctor --agent ada --probe")
  })

  it("names ouro in startup warnings even when the daemon started", async () => {
    v2Agent("ada", "stopped")
    const { deps } = cli({ "up ada": ok("daemon started. Couldn't confirm automatic startup. Retry `ouro-v2 up --agent ada`.\n") })
    const result = await runOuroCli(["up"], { ...deps, isTTY: false })
    expect(result).toContain("Retry `ouro up --agent ada`.")
  })

  it("starts each agent that belongs here, goes on after one fails, and exits 1", async () => {
    v2Agent("ada", "stopped")
    v2Agent("bea", "stopped")
    v2Agent("cy", "cloned")
    v2Agent("dee", "stopped", { enabled: false })
    const { deps, asked } = cli({ "up ada": { exitCode: 1, stdout: "", stderr: "launchd said no\n" } })

    const progress = vi.fn()

    expect(await runOuroCli(["up"], { ...deps, writeRaw: progress, isTTY: false })).toBe([
      "ada: couldn't start.",
      "  launchd said no",
      "up bea: done",
      "cy: hasn't run on this machine. Start it here: ouro up --agent cy",
      "dee: disabled",
      "If something seems off: ouro doctor",
    ].join("\n"))
    expect(asked).toEqual(["up ada", "up bea"])
    const marks = progress.mock.calls.join("")
    expect(marks).toContain("✗ starting ada")
    expect(marks).toContain("✓ starting bea")
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
  })

  it("counts an agent launchd is meant to run here, even with no state yet", async () => {
    v2Agent("ada", "cloned")
    fs.mkdirSync(path.join(home, "Library", "LaunchAgents"), { recursive: true })
    fs.writeFileSync(path.join(home, "Library", "LaunchAgents", "bot.ouro.v2.ada.plist"), "")
    const { deps, asked } = cli()
    await runOuroCli(["up"], deps)
    expect(asked).toEqual(["up ada"])
  })

  it("starts the ouro-v2 agents and then v1's on a mixed machine, even when ouro-v2 is missing", async () => {
    v2Agent("ada", "stopped")
    bundle("butler", V1)
    const { deps } = cli({ "up ada": null })
    await expect(runOuroCli(["up"], deps)).rejects.toThrow("went on to v1")
    expect(deps.writeStdout).toHaveBeenCalledWith(expect.stringMatching(/^ada: couldn't start\.\n {2}ada runs on ouro-v2, and ouro-v2 isn't on this terminal's PATH/))
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("starts only the ouro-v2 agent --agent names, one that never ran here included", async () => {
    v2Agent("ada", "cloned")
    v2Agent("bea", "stopped")
    bundle("butler", V1)
    const { deps, asked } = cli({ "up ada": ok("") })
    expect(await runOuroCli(["up", "--agent", "ada"], deps)).toBe("ada: started")
    expect(asked).toEqual(["up ada"])
  })

  it("starts only v1 for a v1 agent, and says who shares its daemon", async () => {
    v2Agent("ada", "stopped")
    bundle("butler", V1)
    const alone = cli()
    await expect(runOuroCli(["up", "--agent", "butler"], alone.deps)).rejects.toThrow("went on to v1")
    expect(alone.deps.writeStdout).not.toHaveBeenCalledWith(expect.stringContaining("together"))

    bundle("aide", V1)
    const shared = cli()
    await expect(runOuroCli(["up", "--agent", "butler"], shared.deps)).rejects.toThrow("went on to v1")
    expect(shared.deps.writeStdout).toHaveBeenCalledWith("butler runs on v1, which starts every v1 agent here together: aide, butler.")
    expect(shared.asked).toEqual([])
  })

  it("refuses a name no agent here has", async () => {
    await expect(runOuroCli(["up", "--agent", "zed"], cli().deps)).rejects.toMatchObject({ code: "no-agent", message: "There is no agent named zed to run here. There are no agents here." })
    v2Agent("bea", "stopped")
    bundle("ada", V1)
    await expect(runOuroCli(["up", "--agent", "zed"], cli().deps)).rejects.toMatchObject({ code: "no-agent", message: "There is no agent named zed to run here. Agents here: ada, bea." })
  })

  it("never takes a name for one of v1's because the disk finds a folder for it", async () => {
    v2Agent("ada", "stopped")
    bundle("SerpentGuide", { ...V1, kind: "library" })
    bundle("butler", { ...V1, enabled: false })
    const { deps, asked } = cli({}, true)
    await runOuroCli(["up", "--agent", "Ada"], deps)
    await runOuroCli(["stop", "--agent", "ADA"], deps)
    await runOuroCli(["status", "--agent", "Ada"], deps)
    const repaired = vi.fn(async () => 0)
    await runOuroCli(["repair", "--agent", "Ada"], { ...deps, runV2Command: repaired })
    expect(repaired).toHaveBeenCalledWith("doctor", ["doctor", "--fix", "--probe", "--bundle", path.join(bundlesRoot, "ada.ouro")])
    expect(asked).toEqual(["up ada", "down ada", "status ada"])
    for (const name of ["SerpentGuide", "butler"]) {
      await expect(runOuroCli(["up", "--agent", name], deps)).rejects.toMatchObject({ code: "no-agent" })
      await expect(runOuroCli(["stop", "--agent", name], deps)).rejects.toMatchObject({ code: "no-agent" })
    }
    await expect(runOuroCli(["status", "--agent", "zed"], deps)).rejects.toMatchObject({ code: "no-agent" })
    await expect(runOuroCli(["status", "--agent", "butler", "--json"], deps)).rejects.toThrow("only for an agent that runs on ouro-v2")
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it("never stops v1's daemon for a disabled v1 agent, and still lets v1's up help it", async () => {
    bundle("butler", V1)
    bundle("old", { ...V1, enabled: false })
    const { deps } = cli({}, true)
    await expect(runOuroCli(["stop", "--agent", "old"], deps)).rejects.toMatchObject({ code: "no-agent" })
    expect(deps.sendCommand).not.toHaveBeenCalled()
    await expect(runOuroCli(["up", "--agent", "old"], deps)).rejects.toThrow("went on to v1")
    expect(deps.writeStdout).not.toHaveBeenCalledWith(expect.stringContaining("old runs on v1"))
  })

  it("refuses a word it doesn't know instead of acting on every agent", async () => {
    v2Agent("ada", "live")
    const { deps, asked } = cli()
    for (const args of [["up", "ada"], ["up", "--agent"], ["up", "--agent", ""], ["stop", "bea"], ["stop", "--agent"], ["down", "--agent", ""]]) {
      await expect(runOuroCli(args, deps), args.join(" ")).rejects.toThrow("Usage: ouro")
    }
    expect(asked).toEqual([])
  })

  it("doesn't start a disabled agent whose bundle is a link", async () => {
    const root = v2Agent("ada", "stopped", { enabled: false })
    fs.renameSync(root, path.join(home, "kept"))
    fs.symlinkSync(path.join(home, "kept"), root)
    const { deps, asked } = cli()
    expect(await runOuroCli(["up"], deps)).toContain("ada: disabled")
    expect(asked).toEqual([])
  })
})

describe("ouro status", () => {
  it("passes on a status ouro-v2 could only partly read, and still exits 1", async () => {
    v2Agent("ada", "live")
    const text = cli({ "status ada": { exitCode: 1, stdout: "", stderr: "warning: slow\nagent ada: partly read (daemon up)\n  partial status: too slow; not read: records\n" } })
    const said = await runOuroCli(["status"], text.deps)
    expect(said).toContain("agent ada: partly read (daemon up)\n  partial status: too slow; not read: records")
    expect(said).not.toContain("couldn't be checked")
    expect(text.deps.setExitCode).toHaveBeenCalledWith(1)

    const card = { state: "uncertain", data: { status: "partial", ready: false, daemon_running: true, running_jobs: null } }
    const machine = cli({ "status ada": { exitCode: 1, stdout: JSON.stringify(card), stderr: "" } })
    const read = JSON.parse(await runOuroCli(["status", "--agent", "ada", "--json"], machine.deps))
    expect(read).toMatchObject({ agent: "ada", status: "partial", running: true, running_jobs: null })
    expect(read).not.toHaveProperty("error")
    expect(machine.deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("keeps a stopped agent's partial headline consistent with its JSON", async () => {
    v2Agent("ada", "stopped")
    const headline = "agent ada: partly read\n  partial status: deadline expired; not read: records\n"
    for (const args of [[], ["--agent", "ada"]]) {
      const text = cli({ "status ada": { exitCode: 1, stdout: "", stderr: headline } })
      const said = await runOuroCli(["status", ...args], text.deps)
      expect(said).toContain(headline.trimEnd())
      expect(said).not.toContain("ada: stopped. Start it:")
      expect(text.deps.setExitCode).toHaveBeenCalledWith(1)
    }
    const card = { state: "uncertain", data: { status: "partial", ready: false, daemon_running: false, running_jobs: null } }
    const json = cli({ "status ada": { exitCode: 1, stdout: JSON.stringify(card), stderr: "" } })
    expect(JSON.parse(await runOuroCli(["status", "--agent", "ada", "--json"], json.deps)))
      .toMatchObject({ status: "partial", ready: false, running: false, running_jobs: null })
    expect(json.deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("still says an agent couldn't be checked when ouro-v2 gave an error", async () => {
    v2Agent("ada", "live")
    const failed = JSON.stringify({ state: "failed", data: { status: "partial" } })
    for (const [args, answer] of [
      [[], { exitCode: 1, stdout: "", stderr: "ouro-v2: status failed: no such table\n" }],
      [["--json"], { exitCode: 1, stdout: failed, stderr: "" }],
    ] as const) {
      const { deps } = cli({ "status ada": answer })
      const said = await runOuroCli(["status", "--agent", "ada", ...args], deps)
      expect(said).toMatch(args.length ? /"error"/ : /couldn't be checked/)
      expect(deps.setExitCode).toHaveBeenCalledWith(1)
    }
  })

  it.each(["synced", "linked"])("verifies a %s first start before choosing v1 or v2", async (kind) => {
    const lane = { provider: "stand-in", model: "m1" }
    const root = bundle("first", { name: "first", humanFacing: lane, agentFacing: lane, sync: { enabled: kind === "synced" } })
    fs.mkdirSync(path.join(root, "state"))
    fs.writeFileSync(path.join(root, "state", "daemon.starting.owner"), "[1,1]")
    if (kind === "linked") {
      const kept = path.join(home, "kept")
      fs.renameSync(root, kept)
      fs.symlinkSync(kept, root)
    }

    const starting = ok("agent first: daemon is starting\n")
    const only = cli({ "status first": starting })
    expect(await runOuroCli(["status"], only.deps)).toContain("agent first: daemon is starting")
    expect(only.deps.sendCommand).not.toHaveBeenCalled()
    expect(only.asked).toEqual(["status first"])
    const card = ok(JSON.stringify({ data: { status: "starting", ready: false, daemon_running: false } }))
    const named = cli({ "status first": card })
    expect(JSON.parse(await runOuroCli(["status", "--agent", "first", "--json"], named.deps))).toMatchObject({ status: "starting", here: true, running: false })
    expect(named.asked).toEqual(["status first --json"])

    const stale = cli({ "status first": ok("agent first: ready\n") }, true)
    expect(await runOuroCli(["status"], stale.deps)).toContain("v1 answered daemon.status")
    expect(stale.deps.writeStdout).not.toHaveBeenCalledWith(expect.stringContaining("agent first"))
    expect(stale.asked).toEqual(["status first"])
    const inactive = cli({ "status first": ok(JSON.stringify({ data: { status: "ready", daemon_running: false } })) }, true)
    await expect(runOuroCli(["status", "--agent", "first", "--json"], inactive.deps)).rejects.toThrow("only for an agent that runs on ouro-v2")

    bundle("other", V1)
    const mixed = cli({ "status first": card }, true)
    expect(JSON.parse(await runOuroCli(["status", "--json"], mixed.deps))).toMatchObject({ v2Agents: [{ agent: "first", status: "starting" }] })
    expect(mixed.deps.sendCommand).toHaveBeenCalledOnce()
    expect(mixed.asked).toEqual(["status first --json"])
    const missing = cli({ "status first": null }, true)
    expect(await runOuroCli(["status"], missing.deps)).toContain("v1 answered daemon.status")
    expect(missing.deps.setExitCode).not.toHaveBeenCalled()
  })

  it("checks a first startup before any v2 bundle metadata, database or daemon descriptor exists", async () => {
    const lane = { provider: "stand-in", model: "m1" }
    const root = bundle("synthetic", { name: "synthetic", humanFacing: lane, agentFacing: lane, senses: { cli: { enabled: true } } })
    fs.mkdirSync(path.join(root, "state"))
    fs.writeFileSync(path.join(root, "state", "daemon.starting.owner"), "[1,1]")

    const plain = cli({ "status synthetic": ok("agent synthetic: daemon is starting\n") })
    expect(await runOuroCli(["status"], plain.deps)).toContain("agent synthetic: daemon is starting")
    expect(plain.asked).toEqual(["status synthetic"])
    expect(plain.deps.sendCommand).not.toHaveBeenCalled()

    const machine = cli({ "status synthetic": ok(JSON.stringify({ data: { status: "starting", ready: false, daemon_running: false } })) })
    expect(JSON.parse(await runOuroCli(["status", "--agent", "synthetic", "--json"], machine.deps))).toMatchObject({
      agent: "synthetic", status: "starting", ready: false, running: false, here: true,
    })
    expect(machine.asked).toEqual(["status synthetic --json"])

    const stale = cli({ "status synthetic": ok(JSON.stringify({ data: { status: "ready", ready: true, daemon_running: false } })) })
    expect(JSON.parse(await runOuroCli(["status", "--json"], stale.deps))).toEqual({
      ok: false, v2Agents: [{ agent: "synthetic", running: false, enabled: true, here: false }],
    })
    expect(stale.asked).toEqual(["status synthetic --json"])
    await expect(runOuroCli(["up"], stale.deps)).rejects.toThrow("went on to v1")
    expect(stale.asked).toEqual(["status synthetic --json"])

    const v1 = bundle("other", V1)
    fs.mkdirSync(path.join(v1, "state"))
    fs.writeFileSync(path.join(v1, "state", "daemon.starting.owner"), "[1,1]")
    const mixed = cli({ "status synthetic": ok("agent synthetic: daemon is starting\n") }, true)
    expect(await runOuroCli(["status"], mixed.deps)).toMatch(/v1 answered daemon\.status[^]*agent synthetic: daemon is starting/)
    expect(mixed.asked).toEqual(["status other", "status synthetic"])
  })

  it("asks ouro-v2 to verify a first startup and leaves a stale marker or a disabled agent alone", async () => {
    for (const name of ["ada", "bea", "cy"]) {
      const root = v2Agent(name, "cloned", { enabled: name !== "cy" })
      fs.mkdirSync(path.join(root, "state"))
      fs.writeFileSync(path.join(root, "state", "daemon.starting.owner"), "[1,1]")
    }
    const starting = { status: "starting", ready: false, daemon_running: false }
    const inactive = { status: "ready", ready: true, daemon_running: false }
    const plain = cli({ "status ada": ok("agent ada: daemon is starting\n"), "status bea": ok("agent bea: ready\n") })
    const text = await runOuroCli(["status"], plain.deps)
    expect(text).toContain("agent ada: daemon is starting")
    expect(text).toContain("bea: hasn't run on this machine")
    expect(text).toContain("cy: disabled")
    expect(plain.asked).toEqual(["status ada", "status bea"])
    const machine = cli({ "status ada": ok(JSON.stringify({ data: starting })), "status bea": ok(JSON.stringify({ data: inactive })) })
    expect(JSON.parse(await runOuroCli(["status", "--json"], machine.deps))).toMatchObject({
      ok: false,
      v2Agents: [
        { agent: "ada", here: true, running: false, status: "starting" },
        { agent: "bea", here: false, running: false },
        { agent: "cy", here: false, running: false, enabled: false },
      ],
    })
    expect(machine.asked).toEqual(["status ada --json", "status bea --json"])
    const ready = { status: "ready", ready: true, daemon_running: true }
    const justStarted = cli({ "status ada": ok(JSON.stringify({ data: ready })) })
    expect(JSON.parse(await runOuroCli(["status", "--agent", "ada", "--json"], justStarted.deps))).toMatchObject({ running: true, here: true })
    const live = "agent ada: ready (daemon up at 127.0.0.1:9000)"
    expect(await runOuroCli(["status", "--agent", "ada"], cli({ "status ada": ok(live) }).deps)).toBe(live)
  })

  it("keeps an agent's startup answer before it has a live descriptor", async () => {
    const root = v2Agent("ada", "stopped")
    const { deps, asked } = cli({ "status ada": ok("agent ada: daemon is starting\n") })
    expect(await runOuroCli(["status", "--agent", "ada"], deps)).toBe("agent ada: daemon is starting")
    expect(asked).toEqual(["status ada"])
    fs.writeFileSync(path.join(root, "state", "daemon.json"), JSON.stringify({ pid: process.pid }))
    const starting = ok(JSON.stringify({ data: { status: "starting", ready: false, daemon_running: false } }))
    const report = await runOuroCli(["status", "--json"], cli({ "status ada": starting }).deps)
    expect(JSON.parse(report)).toMatchObject({ ok: false, v2Agents: [{ status: "starting", running: false }] })
  })

  describe("while a daemon that was told to stop finishes", () => {
    const held = (status: string) => ok(JSON.stringify({ data: { status, ready: false, daemon_running: true } }))
    const gone = ok(JSON.stringify({ data: { status: "ready", ready: true, daemon_running: false } }))
    function finishing(name: string): string {
      const root = v2Agent(name, "stopped")
      fs.writeFileSync(path.join(root, "state", "daemon.starting.owner"), "[1,1,\"stopping\"]")
      return root
    }

    it.each([[], ["--agent", "ada"]])("agrees with ouro-v2 that it isn't stopped yet: status %s %s", async (...named) => {
      const root = finishing("ada")
      for (const status of ["stopping", "not_answering"]) {
        const text = cli({ "status ada": ok(`agent ada: daemon is ${status}\n`) })
        const said = await runOuroCli(["status", ...named], text.deps)
        expect(said).toContain(`agent ada: daemon is ${status}`)
        expect(said).not.toMatch(/stopped|Start it/)
      }
      for (const record of [false, true]) {
        if (record) fs.writeFileSync(path.join(root, "state", "daemon.json"), JSON.stringify({ pid: process.pid }))
        const answer = JSON.parse(await runOuroCli(["status", ...named, "--json"], cli({ "status ada": held("stopping") }).deps))
        const agent = named.length > 0 ? answer : answer.v2Agents[0]
        expect(agent).toMatchObject({ agent: "ada", status: "stopping", running: true, daemon_running: true })
        if (named.length === 0) expect(answer.ok).toBe(false)
      }
    })

    it("still says stopped when only the owner file is left", async () => {
      finishing("ada")
      expect(await runOuroCli(["status"], cli({ "status ada": ok("agent ada: ready\n") }).deps)).toContain("ada: stopped. Start it: ouro up --agent ada")
      const answer = await runOuroCli(["status", "--agent", "ada", "--json"], cli({ "status ada": gone }).deps)
      expect(JSON.parse(answer)).toMatchObject({ running: false, daemon_running: false })
    })

    it("agrees with itself when a daemon comes up, or a turned-off agent's finishes, while it looks", async () => {
      const root = finishing("ada")
      const up = "agent ada: ready (daemon up at 127.0.0.1:9000)"
      expect(await runOuroCli(["status"], cli({ "status ada": ok(`${up}\n`) }).deps)).toContain(up)
      fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ ...JSON.parse(fs.readFileSync(path.join(root, "agent.json"), "utf8")), enabled: false }))
      const answer = await runOuroCli(["status", "--agent", "ada", "--json"], cli({ "status ada": held("stopping") }).deps)
      expect(JSON.parse(answer)).toMatchObject({ enabled: false, running: true, status: "stopping" })
      expect(await runOuroCli(["status"], cli({ "status ada": ok("agent ada: ready\n") }).deps)).toContain("ada: disabled")
    })

    const unknown = "couldn't be checked, so whether it runs is unknown"
    it.each([
      ["starting", ok(JSON.stringify({ data: { status: "starting", ready: false, daemon_running: false } })), "is starting"],
      ["stopping", held("stopping"), "is stopping"],
      ["not answering", held("not_answering"), "is running but not answering"],
      ["unreachable", null, unknown],
      ["silent", TIMED_OUT, unknown],
      ["up by now", held("ready"), "is running"],
      ["gone", gone, null],
    ])("doctor, repair and a bare stop say so too: %s", async (_name, status, says) => {
      finishing("ada")
      v2Agent("bea", "stopped")
      const answers = { "status ada": status, "doctor ada": ok(JSON.stringify({ data: { lines: [] } })) }
      const doctor = await runOuroCli(["doctor", "--agent", "ada"], cli(answers).deps)
      const repair = await runOuroCli(["repair", "--agent", "ada"], { ...cli(answers).deps, runV2Command: vi.fn(async () => 0) })
      const stop = await runOuroCli(["stop"], cli(answers).deps)
      expect(stop).toContain("ouro stop --agent <ada|bea>")
      if (says === null) {
        expect(doctor).toContain("Start it: ouro up --agent ada")
        expect(repair).toBe("ada is stopped. Start it: ouro up --agent ada")
        expect(stop).toContain("Nothing is running here.")
        return
      }
      expect(doctor).not.toContain("Start it")
      if (says !== "is running") expect(doctor).toContain(says)
      expect(repair).toBe(says === "is running" ? "" : `ada ${says}.`)
      expect(stop).toContain(`ada ${says}.`)
      expect(stop).not.toContain("Nothing is running")
    })
  })

  it("shows each agent first by whether it runs, and says how to start a stopped one", async () => {
    v2Agent("ada", "live")
    v2Agent("bea", "stopped")
    v2Agent("cy", "cloned")
    const { deps } = cli({ "status ada": ok("agent ada: ready (daemon up)\nlanes: red; `ouro-v2 doctor --agent ada` says how to repair it\n"), "status bea": ok("agent bea: stopped\n  start it: `ouro-v2 up --agent bea`\nlanes: fine\n") })
    const text = await runOuroCli(["status"], deps)
    expect(text).toContain([
      "agent ada: ready (daemon up)",
      "lanes: red; `ouro doctor --agent ada` says how to repair it",
      "bea: stopped. Start it: ouro up --agent bea",
      "lanes: fine",
      "cy: hasn't run on this machine. Start it here: ouro up --agent cy",
    ].join("\n"))
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it("is ok in JSON only when every agent expected here runs", async () => {
    v2Agent("ada", "live")
    v2Agent("cy", "cloned")
    const card = ok(JSON.stringify({ data: { ready: true, daemon_running: true } }))
    const off = ok(JSON.stringify({ data: { ready: true, daemon_running: false } }))
    const read = async () => JSON.parse(await runOuroCli(["status", "--json"], cli({ "status ada": card, "status bea": off }).deps)) as unknown
    expect(await read()).toEqual({
      ok: true,
      v2Agents: [
        { agent: "ada", running: true, enabled: true, here: true, ready: true, daemon_running: true },
        { agent: "cy", running: false, enabled: true, here: false },
      ],
    })
    v2Agent("bea", "stopped")
    expect(await read()).toMatchObject({ ok: false })
  })

  it("never calls an agent stopped when ouro-v2 doesn't answer or can't be read, and still shows the others", async () => {
    v2Agent("ada", "live")
    v2Agent("bea", "live")
    v2Agent("cy", "live")
    v2Agent("dee", "live")
    const { deps } = cli({ "status ada": TIMED_OUT, "status bea": ok("not json"), "status dee": ok(JSON.stringify({ data: "odd" })), "status cy": { exitCode: 2, stdout: "", stderr: "" } })
    const answer = JSON.parse(await runOuroCli(["status", "--json"], deps)) as { ok: boolean; v2Agents: Array<{ running: unknown; error: string }> }
    expect(answer.ok).toBe(false)
    expect(answer.v2Agents.map(({ running }) => running)).toEqual([null, true, true, true])
    expect(answer.v2Agents[0]!.error).toContain("whether ada runs is unknown")
    expect(answer.v2Agents[1]!.error).toContain("Ask again: ouro status --agent bea")
    expect(answer.v2Agents[3]!.error).toContain("made no sense")
    expect(answer.v2Agents[2]!.error).toContain("exit code 2 and said nothing")
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("says ouro-v2 is missing instead of failing", async () => {
    v2Agent("ada", "live")
    const { deps } = cli({ "status ada": null })
    expect(await runOuroCli(["status"], deps)).toMatch(/ada: couldn't be checked\.\n.*runs on ouro-v2/)
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("adds the ouro-v2 agents to v1's answer, running or not", async () => {
    v2Agent("ada", "live")
    bundle("butler", V1)
    const answers = { "status ada": ok("agent ada: ready\n") }
    expect(await runOuroCli(["status"], cli(answers, true).deps)).toMatch(/v1 answered daemon\.status[^]*\n\nagent ada: ready$/)
    expect(await runOuroCli(["status"], cli(answers).deps)).toMatch(/\n\nagent ada: ready$/)
    const json = JSON.parse(await runOuroCli(["status", "--json"], cli({ "status ada": ok(JSON.stringify({ data: {} })) }).deps)) as { v2Agents: unknown }
    expect(json.v2Agents).toEqual([{ agent: "ada", running: true, enabled: true, here: true }])
    const slow = cli(answers)
    slow.deps.sendCommand.mockRejectedValue(Object.assign(new Error("too slow"), { code: "ETIMEDOUT" }))
    expect(await runOuroCli(["status"], slow.deps)).toMatch(/^daemon status timed out[^]*\n\nagent ada: ready$/)
  })

  it("says when the v1 daemon runs for nobody", async () => {
    v2Agent("ada", "live")
    expect(await runOuroCli(["status"], cli({}, true).deps)).toContain("no agent on this machine uses it. Stop it: ouro stop --v1")
  })

  it("shows one ouro-v2 agent, in JSON too, and refuses JSON for a v1 agent", async () => {
    v2Agent("ada", "live")
    bundle("butler", V1)
    const answers = { "status ada": ok(JSON.stringify({ data: { ready: true } })) }
    expect(JSON.parse(await runOuroCli(["status", "--agent", "ada", "--json"], cli(answers).deps))).toMatchObject({ agent: "ada", ready: true })
    expect(await runOuroCli(["status", "--agent", "ada"], cli({ "status ada": ok("agent ada: ready\n") }).deps)).toBe("agent ada: ready")
    await expect(runOuroCli(["status", "--agent", "butler", "--json"], cli().deps)).rejects.toThrow("takes --json only for an agent that runs on ouro-v2")
  })
})

describe("ouro doctor", () => {
  const red: V2Answer = {
    exitCode: 3,
    stdout: JSON.stringify({ data: { lines: [
      { area: "lanes", ok: true, says: "both answer", fix: null },
      { area: "vault", ok: false, says: "locked", fix: "ouro vault unlock" },
      { area: "disk", ok: false, says: "full" },
      { area: "build", ok: false, says: "older", fix: "run `ouro-v2 restart`" },
    ] } }),
    stderr: "",
  }
  type Result = { categories: Array<{ name: string; checks: Array<{ label: string; status: string; detail?: string }> }>; summary: { failed: number } }
  async function doctor(args: string[], deps: OuroCliDeps): Promise<Result> {
    return JSON.parse(await runOuroCli(["doctor", "--json", ...args], deps)) as Result
  }

  it("gives each ouro-v2 agent its own part and leaves out v1's checks when no agent needs them", async () => {
    v2Agent("ada", "live")
    v2Agent("bea", "live")
    v2Agent("cy", "cloned")
    v2Agent("dee", "stopped")
    const { deps } = cli({ "doctor ada": red, "doctor bea": TIMED_OUT, "doctor dee": red })
    const result = await doctor([], deps)
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    expect(result.categories.map(({ name }) => name)).toEqual(["CLI", "ada", "bea", "cy", "dee"])
    expect(result.categories[4]!.checks[0]).toEqual({ label: "stopped", status: "warn", detail: "Start it: ouro up --agent dee" })
    expect(result.categories[1]!.checks).toEqual([
      { label: "lanes", status: "pass", detail: "both answer" },
      { label: "vault", status: "fail", detail: "locked. Fix: ouro vault unlock" },
      { label: "disk", status: "fail", detail: "full" },
      { label: "build", status: "fail", detail: "older. Fix: run `ouro restart --agent ada`" },
    ])
    expect(result.categories[2]!.checks[0]).toMatchObject({ status: "fail", detail: expect.stringContaining("whether bea runs is unknown") })
    expect(result.categories[3]!.checks[0]).toMatchObject({ status: "pass", label: expect.stringContaining("hasn't run on this machine") })
  })

  it("keeps v1's checks for v1 agents and off the ouro-v2 agent", async () => {
    v2Agent("ada", "live")
    fs.mkdirSync(path.join(bundle("butler", V1), "habits"))
    const result = await doctor([], cli({ "doctor ada": null }).deps)
    const v1Parts = result.categories.filter(({ name }) => name !== "ada")
    expect(v1Parts.length).toBeGreaterThan(3)
    expect(JSON.stringify(v1Parts)).toContain("butler")
    expect(JSON.stringify(v1Parts)).not.toContain("ada.ouro")
    expect(result.categories.at(-1)!.checks[0]!.detail).toContain("isn't on this terminal's PATH")
  })

  it("checks one agent with --agent, and one category without asking ouro-v2", async () => {
    v2Agent("ada", "live")
    bundle("butler", V1)
    expect((await doctor(["--agent", "ada"], cli({ "doctor ada": red }).deps)).categories.map(({ name }) => name)).toEqual(["ada"])
    const v1 = cli()
    expect((await doctor(["--agent", "butler"], v1.deps)).categories.map(({ name }) => name)).not.toContain("ada")
    expect(await runOuroCli(["doctor", "--category", "CLI"], v1.deps)).not.toContain("ada")
    expect(await runOuroCli(["doctor", "--category", "Agents"], v1.deps)).not.toContain("ada")
    await expect(runOuroCli(["doctor", "--category", "CLI", "--agent", "ada"], v1.deps)).rejects.toThrow("Run: ouro doctor --agent ada")
    expect(v1.asked).toEqual([])
    await expect(doctor(["--agent", "zed"], v1.deps)).rejects.toMatchObject({ code: "no-agent" })
    fs.rmSync(path.join(bundlesRoot, "ada.ouro"), { recursive: true })
    expect((await doctor(["--agent", "butler"], v1.deps)).categories.length).toBeGreaterThan(3)
  })
})

describe("ouro stop", () => {
  it("stops the only agent here, one that keeps crashing included, and says how to start it", async () => {
    v2Agent("ada", "stopped")
    bundle("butler", V1)
    const { deps, asked } = cli()
    expect(await runOuroCli(["stop"], deps)).toBe("down ada: done\nStart ada again: ouro up --agent ada")
    expect(asked).toEqual(["down ada"])
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it("names ouro in what a stop says about starting again", async () => {
    v2Agent("ada", "live")
    const { deps } = cli({ "down ada": ok("daemon ada: stopped. launchd (bot.ouro.v2.ada) won't start it until `ouro-v2 up --agent ada` or the next login.\n") })
    expect(await runOuroCli(["stop"], deps)).toContain("until `ouro up --agent ada` or the next login")
  })

  it("stops only v1's daemon where no ouro-v2 agent runs", async () => {
    v2Agent("ada", "cloned")
    bundle("butler", V1)
    const { deps, asked } = cli({}, true)
    expect(await runOuroCli(["down"], deps)).toContain("v1 answered daemon.stop")
    v2Agent("bea", "stopped")
    expect(await runOuroCli(["stop"], deps)).toContain("v1 answered daemon.stop")
    expect(asked).toEqual([])
  })

  it("has launchd let go of v1's daemon when it stops, or is down and about to be started again", async () => {
    bundle("butler", V1)
    const unloadV1Job = vi.fn()
    const { deps } = cli({}, true)
    await runOuroCli(["stop", "--v1"], { ...deps, unloadV1Job })
    expect(unloadV1Job).toHaveBeenCalledOnce()
    const gone = vi.fn(async () => { throw Object.assign(new Error("connect ECONNREFUSED"), { code: "ECONNREFUSED" }) })
    expect(await runOuroCli(["stop", "--v1"], { ...deps, unloadV1Job, sendCommand: gone })).toBe("daemon not running")
    expect(unloadV1Job).toHaveBeenCalledTimes(2)
    await runOuroCli(["status"], { ...deps, unloadV1Job })
    expect(unloadV1Job).toHaveBeenCalledTimes(2)
  })

  it("stops v1 with --all while launchd is between two starts of it", async () => {
    v2Agent("ada", "live")
    bundle("butler", V1)
    const { deps } = cli()
    await runOuroCli(["stop", "--all"], { ...deps, v1JobLoaded: () => true })
    expect(deps.sendCommand).toHaveBeenCalledOnce()
  })

  it("stops the one that runs among several, and nothing when none does", async () => {
    v2Agent("ada", "stopped")
    v2Agent("bea", "stopped")
    const idle = cli()
    expect(await runOuroCli(["stop"], idle.deps)).toContain("name it: ouro stop --agent <ada|bea>")
    v2Agent("cy", "live")
    const one = cli({ "down cy": { exitCode: 1, stdout: "", stderr: "launchd kept it" } })
    expect(await runOuroCli(["stop"], one.deps)).toBe("cy: couldn't stop.\n  launchd kept it")
    expect(one.asked).toEqual(["down cy"])
    expect(one.deps.setExitCode).toHaveBeenCalledWith(1)
    expect(idle.asked).toEqual([])
  })

  it("asks which when several run", async () => {
    v2Agent("ada", "live")
    v2Agent("bea", "live")
    bundle("butler", V1)
    const answer = async (words: string) => {
      const run = cli({}, true)
      const promptInput = vi.fn(async () => words)
      await runOuroCli(["stop"], { ...run.deps, promptInput })
      return { asked: run.asked, v1: run.deps.sendCommand.mock.calls.length, question: promptInput.mock.calls[0] as unknown as string[] }
    }
    const byNumber = await answer("2")
    expect(byNumber.question[0]).toBe("Which should stop?\n1. ada\n2. bea\n3. the v1 daemon, which runs butler\n4. all of them\nChoose [1-4] or type a name: ")
    expect(byNumber).toMatchObject({ asked: ["down bea"], v1: 0 })
    expect(await answer("Ada")).toMatchObject({ asked: ["down ada"], v1: 0 })
    expect(await answer("butler")).toMatchObject({ asked: [], v1: 1 })
    expect(await answer("all")).toMatchObject({ asked: ["down ada", "down bea"], v1: 1 })
    await expect(answer("")).rejects.toMatchObject({ code: "which-agent" })
  })

  it("stops nothing from a script when several run, and lists the commands", async () => {
    v2Agent("ada", "live")
    const { deps, asked } = cli({}, true)
    const refusal = { code: "which-agent", message: [
      "Several things run here, so nothing was stopped. Run one of these:",
      "  ouro stop --agent ada   stops ada",
      "  ouro stop --v1   stops the v1 daemon",
      "  ouro stop --all   stops all of them",
    ].join("\n") }
    await expect(runOuroCli(["stop"], deps)).rejects.toMatchObject(refusal)
    await expect(runOuroCli(["stop"], { ...deps, promptInput: async () => "1", canAskPerson: () => false })).rejects.toMatchObject(refusal)
    expect(asked).toEqual([])
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it("takes --all, --v1 and --agent", async () => {
    v2Agent("ada", "live")
    v2Agent("bea", "stopped")
    bundle("butler", V1)
    const run = async (args: string[]) => {
      const { deps, asked } = cli({ "down ada": ok("") }, true)
      const text = await runOuroCli(["stop", ...args], deps)
      return { text, asked, v1: deps.sendCommand.mock.calls.length }
    }
    expect(await run(["--all"])).toMatchObject({ asked: ["down ada", "down bea"], v1: 1 })
    expect(await run(["--v1"])).toMatchObject({ asked: [], v1: 1 })
    expect(await run(["--agent", "ada"])).toEqual({ text: "ada: stopped\nStart ada again: ouro up --agent ada", asked: ["down ada"], v1: 0 })
    expect(await run(["--agent", "butler"])).toMatchObject({ asked: [], v1: 1 })
    await expect(run(["--v1", "--all"])).rejects.toThrow("Usage: ouro stop [--agent <name> | --v1 | --all]")
    bundle("aide", V1)
    await expect(run(["--agent", "butler"])).rejects.toMatchObject({ code: "which-agent", message: "butler shares the v1 daemon with aide, so it can't stop alone. Stop them all: ouro stop --v1" })
  })

  it("leaves the v1 daemon out of the choices when it isn't running", async () => {
    v2Agent("ada", "live")
    v2Agent("bea", "live")
    const { code, message } = await runOuroCli(["stop"], cli().deps).catch((error) => error)
    expect(code).toBe("which-agent")
    expect(message).not.toContain("--v1")
  })

  it("offers a leftover v1 daemon by itself when it runs no agent", async () => {
    v2Agent("ada", "live")
    await expect(runOuroCli(["stop"], cli({}, true).deps)).rejects.toMatchObject({ code: "which-agent", message: expect.stringContaining("ouro stop --v1   stops the v1 daemon\n") })
  })

  it("asks the installed ouro-v2, and reports it missing where a test gave no stand-in", async () => {
    v2Agent("ada", "live")
    const { deps } = cli()
    expect(await runOuroCli(["stop"], { ...deps, captureV2Command: undefined })).toContain("isn't on this terminal's PATH")

    const guard = Symbol.for("ouro.test.noRealOuroV2")
    fs.writeFileSync(path.join(home, "ouro-v2"), "#!/bin/sh\nexit 0\n", { mode: 0o755 })
    vi.stubEnv("PATH", home)
    Reflect.deleteProperty(globalThis, guard)
    try {
      expect(await runOuroCli(["stop"], { ...deps, captureV2Command: undefined })).toBe("ada: stopped\nStart ada again: ouro up --agent ada")
    } finally {
      Reflect.set(globalThis, guard, true)
    }
  })
})

describe("captureV2Command", () => {
  function install(script: string): { searchPath: string; homeDir: string } {
    fs.writeFileSync(path.join(home, "ouro-v2"), script, { mode: 0o755 })
    return { searchPath: home, homeDir: home }
  }

  it("keeps what it printed and how it ended", async () => {
    const lookup = install("#!/bin/sh\necho \"out $*\"\necho err >&2\nexit 3\n")
    expect(await captureV2Command(["doctor", "--json"], lookup)).toEqual({ exitCode: 3, stdout: "out doctor --json\n", stderr: "err\n" })
  })

  it("returns while a daemon it left running still holds its output", async () => {
    const lookup = install("#!/bin/sh\nsleep 20 &\necho up\n")
    expect(await captureV2Command(["up"], { ...lookup, withinMs: 10_000 })).toMatchObject({ exitCode: 0, stdout: "up\n" })
  })

  it("stops waiting for one that doesn't answer", async () => {
    const lookup = install("#!/bin/sh\nexec sleep 20\n")
    expect(await captureV2Command(["status"], { ...lookup, withinMs: 200 })).toMatchObject({ exitCode: null })
  })

  it("lets a slow one finish by itself when asked to, and keeps what it goes on to print", async () => {
    const lookup = install("#!/bin/sh\nsleep 1\necho \"$$ $(ps -o pgid= -p $$)\"\necho late >&2\n")
    const answer = await captureV2Command(["run-turn"], { ...lookup, withinMs: 200, leaveRunning: true })
    expect(answer).toMatchObject({ exitCode: null })
    const dir = answer!.outputDir!
    homes.push(dir)
    await vi.waitFor(() => expect(fs.readFileSync(path.join(dir, "err"), "utf-8")).toBe("late\n"))
    // Its own process group, so ending the caller's launchd job doesn't end the turn.
    const [pid, group] = fs.readFileSync(path.join(dir, "out"), "utf-8").trim().split(/\s+/)
    expect(group).toBe(pid)
  })

  it("reads a signal as a failure, and says when it can't start or isn't there", async () => {
    expect(await captureV2Command(["status"], install("#!/bin/sh\nkill -TERM $$\n"))).toMatchObject({ exitCode: 143 })
    expect(await captureV2Command(["status"], install("#!/no/such/program\n"))).toMatchObject({ exitCode: 126, stderr: expect.stringContaining("can't start") })
    fs.rmSync(path.join(home, "ouro-v2"))
    expect(await captureV2Command(["status"], { searchPath: home, homeDir: home })).toBeNull()
  })
})
