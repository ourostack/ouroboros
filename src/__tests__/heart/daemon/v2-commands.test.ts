import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"

import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { CLI_COMMANDS } from "../../../heart/daemon/cli-manifest"
import { V2_COMMANDS as DECLARED } from "../../../heart/daemon/cli-commands/v2"
import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { parseOuroCommand } from "../../../heart/daemon/cli-parse"
import { runA2AProgram, runV2Command } from "../../../heart/daemon/v2-daemon"
import { guardInvocation } from "../../../repertoire/guardrails"

const V2_COMMANDS = DECLARED.filter((command) => command.v2)

/** What a launchd job, a test, a one-off credential or `ouro connect` passes: ouro leaves these to `ouro-v2` itself. */
const ONLY_OURO_V2 = ["connect", "replacing", "synthetic", "credential-stdin", "credential-file", "allow-env", "listen", "public-url", "server-url", "sense", "app-id", "allowed-tenant", "may-write", "rotate-missing-mail-keys", "account-sid", "number", "voice", "speech-model", "realtime-model"]

const roots: string[] = []
const LANES = { version: 2, enabled: true, outward: { provider: "anthropic", model: "m" }, inner: { provider: "anthropic", model: "m" } }
const VAULT = { vault: { email: "b@ouro.bot", serverUrl: "https://vault.ouroboros.bot" } }

/** A temporary home whose agents run on the engine named. */
function home(agents: Record<string, "v1" | "v2">): string {
  const bundlesRoot = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-commands-")), "AgentBundles")
  roots.push(path.dirname(bundlesRoot))
  fs.mkdirSync(bundlesRoot)
  for (const [agent, engine] of Object.entries(agents)) {
    const root = path.join(bundlesRoot, `${agent}.ouro`)
    fs.mkdirSync(root)
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify(engine === "v2" ? LANES : { ...LANES, ...VAULT }))
    if (engine === "v2") fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  }
  return bundlesRoot
}

function cli(bundlesRoot: string, over: Partial<OuroCliDeps> = {}) {
  const deps = {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot,
    sendCommand: vi.fn(async () => ({ ok: true })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => ""),
    canAskPerson: () => false,
    setExitCode: vi.fn(),
    runV2Command: vi.fn(async (_name: string, _args: string[]): Promise<number | null> => 0),
    ...over,
  }
  const run = async (...args: string[]) => {
    const gated = gateCommandArgs(args, false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  return { deps, run }
}

afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

describe("commands ouro-v2 does", () => {
  it.each([
    [["sessions", "--show", "s1", "--message", "m1", "--limit", "5", "--json"], "sessions"],
    [["sessions", "s1"], "sessions"],
    [["sessions", "--session", "s1"], "sessions"],
    [["obligations", "--status", "all", "--friend", "Ari"], "obligations"],
    [["obligations", "--all", "--to", "Ari"], "obligations"],
    [["memory", "search", "coffee", "order", "--kind", "note"], "memory search"],
    [["ax", "usage", "--days=7"], "ax usage"],
    [["flight", "XY123", "2027-03-04", "--from", "JFK", "--watch", "trip"], "flight"],
    [["peer-board", "--json"], "peer-board"],
    [["bundle", "inspect"], "bundle inspect"],
    [["backup", "list", "--json"], "backup list"],
    [["backup", "verify", "a b.db"], "backup verify"],
    [["backup", "--keep", "14"], "backup"],
    [["restart", "--json"], "restart"],
    [["restart", "--sense", "mail"], "restart"],
    [["undo-later", "cp a b", "--what", "a new model", "--minutes", "10"], "undo-later"],
    [["undo-later", "keep", "2"], "undo-later keep"],
    [["cancel", "--session", "cli"], "cancel"],
    [["senses", "--pause"], "senses"],
    [["approvals", "--json"], "approvals"],
    [["doctor", "--probe"], "doctor --probe"],
    [["doctor", "--sense", "mail", "--json"], "doctor --sense"],
    [["auth", "--provider", "github-copilot", "--second", "--credential-stdin"], "auth --second"],
    [["auth", "--provider", "anthropic", "--from-vault", "--replace"], "auth --from-vault"],
    [["auth", "--provider", "openai", "--check", "--json"], "auth --check"],
    [["run-turn", "--message", "say --agent", "--session", "s"], "run-turn"],
    [["run-turn", "--message", "hello world", "--from", "Fixture Relay", "--why", "check status"], "run-turn"],
    [["run-turn", "--message=ping", "--from=Relay", "--why=--trust=family"], "run-turn"],
    [["friction", "add", "--component", "c", "--severity", "low", "it", "stuck"], "friction add"],
    [["db", "compact", "--retain-days", "9"], "db compact"],
    [["migrate-arc", "--export"], "migrate-arc"],
    [["mcp", "updates", "friends", "--mode", "pinned"], "mcp updates"],
  ])("passes %j on with the only v2 agent's bundle and prints nothing itself", async (args, name) => {
    const bundlesRoot = home({ butler: "v1", slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)

    expect(await run(...args)).toBe("")

    expect(deps.runV2Command.mock.calls).toEqual([[name, [...args, "--bundle", path.join(bundlesRoot, "slugger.ouro")]]])
    expect(deps.writeStdout).not.toHaveBeenCalled()
    expect(deps.setExitCode).not.toHaveBeenCalled()
  })

  it.each([
    ["after the command", ["sessions", "--agent", "slugger", "--json"]],
    ["joined with =", ["sessions", "--agent=slugger", "--json"]],
    ["before the command", ["--agent", "slugger", "sessions", "--json"]],
    ["twice, the nearer one winning", ["--agent", "other", "sessions", "--agent", "slugger", "--json"]],
  ])("takes the agent's name %s", async (_where, args) => {
    const bundlesRoot = home({ slugger: "v2", other: "v2" })
    const { deps, run } = cli(bundlesRoot)
    await run(...args)
    expect(deps.runV2Command).toHaveBeenCalledWith("sessions", ["sessions", "--json", "--bundle", path.join(bundlesRoot, "slugger.ouro")])
  })

  it.each([
    ["before the command", ["--agent", "slugger", "undo-later", "keep", "2"]],
    ["between its words", ["undo-later", "--agent", "slugger", "keep", "2"]],
  ])("confirms a change on the agent named %s", async (_where, args) => {
    const bundlesRoot = home({ slugger: "v2", other: "v2" })
    const { deps, run } = cli(bundlesRoot)
    await run(...args)
    expect(deps.runV2Command.mock.calls).toEqual([["undo-later keep", ["undo-later", "keep", "2", "--bundle", path.join(bundlesRoot, "slugger.ouro")]]])
  })

  it.each([
    [["mcp", "--agent", "slugger", "updates", "friends", "--mode", "auto"]],
    [["mcp", "updates", "friends", "--mode", "auto", "--agent", "slugger"]],
    [["--agent", "slugger", "mcp", "updates", "friends", "--mode", "auto"]],
  ])("changes how one agent's server updates for %j", async (args) => {
    const bundlesRoot = home({ slugger: "v2", other: "v2" })
    const { deps, run } = cli(bundlesRoot)
    await run(...args)
    expect(deps.runV2Command).toHaveBeenCalledWith("mcp updates", ["mcp", "updates", "friends", "--mode", "auto", "--bundle", path.join(bundlesRoot, "slugger.ouro")])
  })

  it.each([
    [["doctor", "--all", "--json"], "doctor --all", ["doctor", "--all", "--json"]],
    [["doctor", "--all", "--tell", "slugger"], "doctor --all", ["doctor", "--all", "--tell", "slugger"]],
    [["doctor", "--tell=slugger"], "doctor --tell", ["doctor", "--tell=slugger"]],
    [["doctor", "--owner=ops/fix"], "doctor --owner", ["doctor", "--owner=ops/fix"]],
    [["doctor", "--agent", "far", "--in-hand", "senses", "--owner", "ops/fix", "--until", "2099-01-31T18:00Z", "--on", "den"], "doctor --in-hand", ["doctor", "--in-hand", "senses", "--owner", "ops/fix", "--until", "2099-01-31T18:00Z", "--on", "den", "--agent", "far"]],
    [["--agent", "far", "doctor", "--in-hand", "senses", "--owner", "ops/fix", "--until", "2099-01-31T18:00Z"], "doctor --in-hand", ["doctor", "--in-hand", "senses", "--owner", "ops/fix", "--until", "2099-01-31T18:00Z", "--agent", "far"]],
  ])("asks about the whole fleet, picking no agent here, for %j", async (args, name, line) => {
    const { deps, run } = cli(home({ butler: "v1", slugger: "v2", ada: "v2" }))
    await run(...args)
    expect(deps.runV2Command.mock.calls).toEqual([[name, line]])
    await expect(run(...args, "--strict")).rejects.toMatchObject({ code: "usage" })
  })

  it("leaves a line that names its own bundle as typed", async () => {
    const { deps, run } = cli(home({}))
    await run("sessions", "--bundle", "/x/a.ouro")
    await run("sessions", "--bundle=/x/a.ouro")
    expect(deps.runV2Command.mock.calls.map(([, args]) => args)).toEqual([["sessions", "--bundle", "/x/a.ouro"], ["sessions", "--bundle=/x/a.ouro"]])
  })

  it("moves a named agent from v1 once v1 is stopped, installing ouro-v2 when there is none", async () => {
    const bundlesRoot = home({ butler: "v1", slugger: "v2" })
    const line = ["migrate-arc", "--bundle", path.join(bundlesRoot, "butler.ouro")]
    const running = cli(bundlesRoot)
    await expect(running.run("migrate-arc", "--agent", "butler")).rejects.toMatchObject({ code: "v1-running", message: expect.stringContaining("ouro stop --v1") })
    expect(running.deps.runV2Command).not.toHaveBeenCalled()

    const checkSocketAlive = vi.fn(async () => false)
    const stopped = cli(bundlesRoot, { checkSocketAlive })
    await stopped.run("migrate-arc", "--agent", "butler")
    expect(stopped.deps.runV2Command.mock.calls).toEqual([["migrate-arc", line]])

    let here = false
    const installOuroV2 = vi.fn(async () => { here = true })
    const fresh = cli(bundlesRoot, { checkSocketAlive, installOuroV2, runV2Command: vi.fn(async () => here ? 0 : null) })
    await fresh.run("migrate-arc", "--agent", "butler")
    expect(installOuroV2).toHaveBeenCalledOnce()
    const none = cli(bundlesRoot, { checkSocketAlive, runV2Command: vi.fn(async () => null) })
    await expect(none.run("migrate-arc", "--agent", "butler")).rejects.toMatchObject({ code: "v2-missing" })
  })

  it("doesn't move one while launchd would start v1 again, v1 is slow to answer, or --bundle names it", async () => {
    const bundlesRoot = home({ butler: "v1" })
    const bundle = path.join(bundlesRoot, "butler.ouro")
    const down = vi.fn(async () => false)
    const slow = vi.fn(async () => true).mockResolvedValueOnce(false)
    for (const over of [{ checkSocketAlive: down, v1JobLoaded: () => true }, { checkSocketAlive: slow }]) {
      const { deps, run } = cli(bundlesRoot, over)
      await expect(run("migrate-arc", "--agent", "butler")).rejects.toMatchObject({ code: "v1-running" })
      expect(deps.runV2Command).not.toHaveBeenCalled()
    }
    await expect(cli(bundlesRoot).run("migrate-arc", "--bundle", bundle)).rejects.toMatchObject({ code: "v1-running", message: expect.stringMatching(/^butler runs on v1/) })
    await expect(cli(bundlesRoot).run("migrate-arc", `--bundle=${bundle}`)).rejects.toMatchObject({ code: "v1-running" })
    const { deps, run } = cli(bundlesRoot)
    await run("migrate-arc", "--bundle")
    expect(deps.runV2Command).toHaveBeenCalledOnce()
  })

  it("leaves an agent on v1 when its move fails, and keeps what was moved when only a later part did", async () => {
    const bundlesRoot = home({ butler: "v1" })
    const bundle = path.join(bundlesRoot, "butler.ouro")
    const database = path.join(bundle, "state", "ouro.db")
    const move = (marks: boolean) => cli(bundlesRoot, {
      checkSocketAlive: vi.fn(async () => false),
      runV2Command: vi.fn(async () => {
        fs.mkdirSync(path.dirname(database), { recursive: true })
        fs.writeFileSync(database, "")
        if (marks) fs.writeFileSync(path.join(bundle, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
        return 1
      }),
    })
    const failed = move(false)
    await failed.run("migrate-arc", "--agent", "butler")
    expect(failed.deps.setExitCode).toHaveBeenCalledWith(1)
    expect(fs.existsSync(database)).toBe(false)
    await expect(cli(bundlesRoot).run("migrate-arc", "--agent", "butler")).rejects.toMatchObject({ code: "v1-running" })
    await move(true).run("migrate-arc", "--agent", "butler")
    expect(fs.existsSync(database)).toBe(true)
  })

  it.each([
    ["its home", { home: { machineId: "machine_there", machineName: "studio" } }, "ouro move butler here"],
    ["one it is present on", { presence: { schema: 1, machines: [{ machineId: "machine_there", name: "studio", role: "peer" }] } }, "take that machine out of `presence`"],
  ])("doesn't move an agent that v1 may run on another machine, %s", async (_which, more, fix) => {
    const bundlesRoot = home({ butler: "v1" })
    fs.writeFileSync(path.join(bundlesRoot, "butler.ouro", "agent.json"), JSON.stringify({ ...LANES, ...VAULT, ...more }))
    const { deps, run } = cli(bundlesRoot, { checkSocketAlive: vi.fn(async () => false) })
    const refusal = await run("migrate-arc", "--agent", "butler").catch((error: unknown) => error)
    expect(refusal).toMatchObject({ code: "v1-elsewhere", message: expect.stringContaining("on studio") })
    expect((refusal as Error).message).toContain(fix)
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("keeps --json clean while it installs ouro-v2, and says when v1 started during the move", async () => {
    const bundlesRoot = home({ butler: "v1" })
    let here = false
    const writeStderr = vi.fn()
    const { deps, run } = cli(bundlesRoot, {
      writeStderr,
      checkSocketAlive: vi.fn(async () => here),
      installOuroV2: async () => { here = true },
      runV2Command: vi.fn(async () => here ? 0 : null),
    })
    await run("migrate-arc", "--agent", "butler", "--json")
    expect(deps.writeStdout).not.toHaveBeenCalled()
    expect(writeStderr.mock.calls.flat()).toEqual([expect.stringContaining("Installing"), expect.stringContaining("ouro stop --v1")])
    const installOuroV2 = vi.fn()
    await expect(cli(bundlesRoot, { installOuroV2, runV2Command: vi.fn(async () => null) }).run("bundle", "inspect", "--agent", "butler")).rejects.toMatchObject({ code: "v2-missing" })
    expect(installOuroV2).not.toHaveBeenCalled()
  })

  it("looks at a named agent on v1 while v1 runs", async () => {
    const bundlesRoot = home({ butler: "v1" })
    const { deps, run } = cli(bundlesRoot)
    await run("bundle", "inspect", "--agent", "butler", "--json")
    expect(deps.runV2Command.mock.calls).toEqual([["bundle inspect", ["bundle", "inspect", "--json", "--bundle", path.join(bundlesRoot, "butler.ouro")]]])
  })

  it("never picks an agent to move from v1 by itself", async () => {
    const { deps, run } = cli(home({ butler: "v1" }), { checkSocketAlive: vi.fn(async () => false) })
    await expect(run("migrate-arc")).rejects.toMatchObject({ code: "no-agent", message: expect.stringContaining("For an agent on v1, run: ouro migrate-arc --agent <name>") })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([
    [["friend", "list"]],
    [["friend", "show", "f1"]],
    [["friend", "create", "--name", "Kit"]],
    [["friend", "create", "--name", "Kit", "--trust", "friend"]],
    [["friend", "update", "f1", "--trust", "friend"]],
    [["friend", "update", "f1", "--admission", "active", "--initiative", "proactive", "--profile", "p"]],
    [["friend", "link", "--friend", "f1", "--provider", "aad", "--external-id", "x"]],
    [["friend", "unlink", "--friend", "f1", "--provider", "aad", "--external-id", "x"]],
  ])("has ouro-v2 do `ouro %s` for its own agent, and not for one on v1", async (args) => {
    const bundlesRoot = home({ butler: "v1", slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)
    await run(...args, "--agent", "slugger")
    const name = args.slice(0, 2).join(" ")
    expect(deps.runV2Command.mock.calls).toEqual([[name, [...args, "--bundle", path.join(bundlesRoot, "slugger.ouro")]]])
    expect(deps.writeStdout).not.toHaveBeenCalled()
    await run(...args, "--agent", "butler")
    expect(deps.runV2Command).toHaveBeenCalledOnce()
    expect(deps.writeStdout).toHaveBeenCalledOnce()
  })

  it("takes the older word for a link, and gives no link code an ouro-v2 agent wouldn't take", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)
    await run("link", "slugger", "--friend", "f1", "--provider", "aad", "--external-id", "x")
    expect(deps.runV2Command.mock.calls[0]![0]).toBe("friend link")
    await expect(run("friend", "link", "--agent", "slugger", "--channel", "teams")).rejects.toMatchObject({ code: "runs-on-v2", message: expect.stringContaining("ouro friend list --agent slugger") })
    expect(fs.existsSync(path.join(bundlesRoot, "slugger.ouro", "state"))).toBe(false)
  })

  it("times the engine without asking for an agent", async () => {
    const { deps, run } = cli(home({ a: "v2", b: "v2" }))
    await run("time-turns", "--count", "5")
    expect(deps.runV2Command.mock.calls).toEqual([["time-turns", ["time-turns", "--count", "5"]]])
  })

  it("sets up this Mac's messages without asking for an agent", async () => {
    const { deps, run } = cli(home({ a: "v2", b: "v2" }))
    await run("connect-messages", "--json")
    expect(deps.runV2Command.mock.calls).toEqual([["connect-messages", ["connect-messages", "--json"]]])
  })

  it.each([["run-turn", "msg"], ["friction add", "desk friction add"], ["sessions", "session list"]])("names the v1 command that does the job of %s, and ouro has it", async (name, instead) => {
    const args = name.split(" ")
    const refusal = await cli(home({ butler: "v1" })).run(...args, "--agent", "butler").catch((error: unknown) => error)
    expect(refusal).toMatchObject({ code: "needs-v2", message: expect.stringContaining(`For butler, run: ouro ${instead} `) })
    await expect(cli(home({ butler: "v1" })).run(...args)).rejects.toMatchObject({ code: "no-agent", message: expect.stringMatching(new RegExp(`run: ouro ${instead} .*<name>$`)) })
    // The line it names is one ouro takes, for that agent.
    const line = [...(refusal as Error).message.split("run: ouro ")[1]!.matchAll(/"([^"]*)"|(\S+)/g)].map(([, quoted, bare]) => quoted ?? bare!)
    const gated = gateCommandArgs(line)
    expect(gated).toMatchObject({ kind: "pass" })
    expect(JSON.stringify(parseOuroCommand((gated as { args: string[] }).args))).toContain('"butler"')
    expect(CLI_COMMANDS.map((command) => command.name)).toContain(instead)
  })

  it("lists models for an agent on either engine, and asks which when both are here", async () => {
    const bundlesRoot = home({ butler: "v1", slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)
    expect(await run("models", "--use", "m", "--lane", "inner", "--agent", "slugger")).toBe("")
    expect(deps.runV2Command.mock.calls).toEqual([["models", ["models", "--use", "m", "--lane", "inner", "--bundle", path.join(bundlesRoot, "slugger.ouro")]]])
    await expect(run("models", "--agent", "butler")).rejects.toMatchObject({ code: "models-unavailable", message: expect.stringContaining("can't list anthropic's models") })
    // Only the agent on ouro-v2 can take --use, so it needs no name.
    deps.runV2Command.mockClear()
    await run("models", "--use=m", "--lane", "inner")
    expect(deps.runV2Command.mock.calls[0][1].at(-1)).toBe(path.join(bundlesRoot, "slugger.ouro"))
    await expect(run("models")).rejects.toMatchObject({ code: "which-agent", message: expect.stringContaining("butler, slugger") })
    await expect(run("models", "--use", "m", "--agent", "butler")).rejects.toMatchObject({ code: "needs-v2", message: expect.stringMatching(/takes no --use\. .* run: ouro use --agent butler --lane /) })
    expect(deps.runV2Command).toHaveBeenCalledOnce()
    await expect(run("models", "--second", "--test", "--agent", "butler")).rejects.toMatchObject({ code: "needs-v2", message: expect.stringMatching(/run: ouro auth verify --agent butler$/) })
    await expect(run("models", "--test", "--agent", "butler")).rejects.toMatchObject({ code: "needs-v2", message: expect.stringMatching(/run: ouro auth verify --agent butler$/) })
    await expect(cli(home({ butler: "v1" })).run("models")).rejects.toMatchObject({ code: "models-unavailable" })
    await expect(cli(home({ butler: "v1" })).run("models", "--use", "m")).rejects.toMatchObject({ code: "needs-v2", message: expect.stringContaining("ouro use --agent butler") })
    await expect(cli(home({})).run("models")).rejects.toMatchObject({ code: "no-agent" })
    await expect(run("models", "--agent", "nobody")).rejects.toMatchObject({ code: "no-agent", message: expect.stringContaining("no agent named nobody") })
  })

  it("lists models for a v1 agent that is switched off", async () => {
    const bundlesRoot = home({ butler: "v1", slugger: "v2" })
    fs.writeFileSync(path.join(bundlesRoot, "butler.ouro", "agent.json"), JSON.stringify({ ...LANES, ...VAULT, enabled: false }))
    await expect(cli(bundlesRoot).run("models", "--agent", "butler")).rejects.toMatchObject({ code: "models-unavailable" })
  })

  it("exits as ouro-v2 did", async () => {
    const { deps, run } = cli(home({ slugger: "v2" }), { runV2Command: vi.fn(async () => 3) })
    await run("sessions")
    expect(deps.setExitCode).toHaveBeenCalledWith(3)
  })

  it.each([
    ["no agent here", {}, ["obligations"], "no-agent", "No agent here runs on ouro-v2."],
    ["only v1 agents", { butler: "v1" }, ["sessions"], "no-agent", "No agent here runs on ouro-v2. For an agent on v1, run: ouro session list --agent <name>"],
    ["several to move and one still on v1", { a: "v2", b: "v2", butler: "v1" }, ["migrate-arc"], "which-agent", "For an agent on v1, run: ouro migrate-arc --agent <name>"],
    ["several and no one to ask", { a: "v2", b: "v2", butler: "v1" }, ["obligations"], "which-agent", "a, b"],
    ["an unknown name", { slugger: "v2" }, ["obligations", "--agent", "slugge"], "no-agent", "There is no agent named slugge here. Agents here that run on ouro-v2: slugger."],
    ["a v1 agent", { butler: "v1", slugger: "v2" }, ["obligations", "--agent", "butler"], "needs-v2", "butler runs on v1. Agents here that run on ouro-v2: slugger."],
    ["a v1 agent's sessions", { butler: "v1" }, ["sessions", "--agent", "butler"], "needs-v2", "For butler, run: ouro session list --agent butler"],
  ] as Array<[string, Record<string, "v1" | "v2">, string[], string, string]>)("refuses with a code and the way on: %s", async (_case, agents, args, code, text) => {
    const { deps, run } = cli(home(agents))
    const refusal = await run(...args).catch((error: unknown) => error)
    expect(refusal).toMatchObject({ code, message: expect.stringContaining(text) })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("checks a backup file without asking whose it is, but asks for a backup given by name", async () => {
    const several = cli(home({ a: "v2", b: "v2" }))
    await several.run("backup", "verify", "/tmp/x.db")
    await several.run("backup", "verify", "package.json")
    expect(several.deps.runV2Command.mock.calls.map(([, args]) => args)).toEqual([["backup", "verify", "/tmp/x.db"], ["backup", "verify", "package.json"]])
    await expect(several.run("backup", "verify", "ouro-1.db")).rejects.toMatchObject({ code: "which-agent", message: expect.stringContaining("a, b") })

    const one = home({ a: "v2" })
    const { deps, run } = cli(one)
    await run("backup", "verify", "/tmp/x.db")
    expect(deps.runV2Command).toHaveBeenCalledWith("backup verify", ["backup", "verify", "/tmp/x.db", "--bundle", path.join(one, "a.ouro")])
  })

  it.each([
    [["attention"], "ouro obligations --agent slugger"],
    [["attention", "show", "ro-1"], "ouro obligations --show ro-1 --agent slugger"],
    [["attention", "history"], "ouro obligations --status all --agent slugger"],
    [["thoughts"], "ouro sessions --agent slugger"],
    [["thoughts", "--json"], "ouro sessions --agent slugger"],
    [["private", "status"], "ouro sessions --agent slugger"],
    [["private", "decisions"], "ouro sessions --agent slugger"],
    [["work", "card"], "ouro obligations --agent slugger"],
    [["work", "sentinel"], "ouro obligations --agent slugger"],
    [["work", "sentinel", "refresh"], "ouro obligations --agent slugger"],
  ])("never answers `ouro %s` from v1's empty records for a v2 agent", async (words, next) => {
    // Named, or the only agent here.
    for (const line of [[...words, "--agent", "slugger"], words]) {
      const { deps, run } = cli(home({ slugger: "v2" }), { listDiscoveredAgents: () => ["slugger"] })
      await expect(run(...line)).rejects.toMatchObject({ code: "runs-on-v2", message: expect.stringMatching(new RegExp(`^slugger runs on ouro-v2, .*Run: ${next}$`)) })
      expect(deps.writeStdout).not.toHaveBeenCalled()
      expect(deps.sendCommand).not.toHaveBeenCalled()
    }
    // What it names is a command ouro takes.
    const handed = cli(home({ slugger: "v2" }))
    await handed.run(...next.split(" ").slice(1))
    expect(handed.deps.runV2Command).toHaveBeenCalledOnce()
  })

  it("still reads a v1 agent's own records", async () => {
    const { deps, run } = cli(home({ ada: "v1", slugger: "v2" }), { scanSessions: async () => [] })
    await run("session", "list", "--agent", "ada")
    await run("thoughts", "--agent", "ada")
    expect(deps.writeStdout.mock.calls.flat()).toEqual(["no active sessions", expect.stringContaining("no private-runtime activity")])
  })

  /** `ouro msg` refuses a message without --why, so what an error suggests has to carry it. */
  function expectMessageThatGoesOut(error: string): void {
    const words = [...error.slice(error.indexOf("Run: ouro ") + 10).matchAll(/"([^"]*)"|(\S+)/g)].map((match) => match[1] ?? match[2]!)
    expect(words.slice(0, 2)).toEqual(["msg", "--to"])
    expect(gateCommandArgs(words)).toMatchObject({ kind: "pass" })
  }

  it.each([
    [["habit", "runs", "--agent", "slugger"]],
    [["habit", "inspect", "run-1", "--agent", "slugger"]],
    [["habit", "summary", "--run-id", "run-1", "--agent", "slugger"]],
    [["habit", "probe", "--agent", "slugger", "--habit", "h", "--no-send"]],
    [["poke", "slugger", "--habit", "h"]],
    [["poke", "slugger", "--task", "t"]],
    [["poke", "slugger", "--await", "a"]],
  ])("says to ask a v2 agent instead of `ouro %s`, even with v1's daemon up", async (words) => {
    const { deps, run } = cli(home({ ada: "v1", slugger: "v2" }))
    const failed = await run(...words).catch((error: Error) => error)
    expect(failed).toMatchObject({ code: "runs-on-v2", message: expect.stringContaining("slugger runs on ouro-v2, ") })
    expectMessageThatGoesOut((failed as Error).message)
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it.each([
    [["mailbox", "send", "--kind", "know", "--subject", "s"]],
    [["mailbox", "read", "L7"]],
    [["mailbox", "wait", "L7"]],
    [["mailbox", "withdraw", "L7", "--reason", "moot"]],
    [["mailbox", "deliver", "L7"]],
  ])("says to ask a v2 agent instead of `ouro %s`, without a name when it is the only one", async (words) => {
    const { deps, run } = cli(home({ slugger: "v2" }))
    const failed = await run(...words).catch((error: Error) => error)
    expect(failed).toMatchObject({ code: "runs-on-v2", message: expect.stringContaining("slugger runs on ouro-v2, ") })
    expectMessageThatGoesOut((failed as Error).message)
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it.each([
    [["mailbox", "list"], "approvals --agent slugger"],
    [["mailbox", "handle", "set", "friend-ari", "+15551234567"], "friend list --agent slugger"],
  ])("names what does the job of `ouro %s` for a v2 agent, and still answers for v1", async (words, next) => {
    const { deps, run } = cli(home({ ada: "v1", slugger: "v2" }))
    await expect(run(...words, "--agent", "slugger")).rejects.toMatchObject({ code: "runs-on-v2", message: expect.stringMatching(new RegExp(`Run: ouro ${next}$`)) })
    expect(deps.sendCommand).not.toHaveBeenCalled()
    await expect(run(...words, "--agent", "ada")).rejects.not.toMatchObject({ code: "runs-on-v2" })
  })

  const down = vi.fn(async () => { throw Object.assign(new Error("connect ENOENT /tmp/ouro-test.sock"), { code: "ENOENT" }) })

  it("still sends v1 agents to `ouro up`, and leaves other failures as they are", async () => {
    const { run } = cli(home({ ada: "v1", slugger: "v2" }), { sendCommand: down })
    for (const words of [["desk", "task", "list", "--agent", "ada"], ["mcp", "list"]]) {
      await expect(run(...words)).rejects.toMatchObject({ code: "daemon-down", message: expect.stringContaining("ouro up") })
    }
    await expect(run("mcp", "list")).rejects.toMatchObject({ message: expect.stringMatching(/--agent slugger$/) })
    await expect(run("mcp", "list", "--agent", "ada")).rejects.toMatchObject({ message: expect.stringMatching(/first$/) })
    await expect(run("poke", "ada", "--task", "t")).rejects.toMatchObject({ code: "ENOENT" })
  })

  it.each([
    [["memory", "search", "coffee", "--help"], "memory search"],
    [["--agent", "slugger", "sessions", "--help"], "sessions"],
    [["nosuch", "thing", "--help"], "nosuch thing"],
    [["--agent", "slugger", "--help"], undefined],
  ])("reads the command %j asks help for", (args, command) => {
    expect(parseOuroCommand(args)).toEqual({ kind: "help", ...(command ? { command } : {}) })
  })

  it("says how to get ouro-v2 when it is missing", async () => {
    const { run } = cli(home({ slugger: "v2" }), { runV2Command: vi.fn(async () => null) })
    await expect(run("sessions")).rejects.toMatchObject({ code: "v2-missing", message: expect.stringMatching(/run: ouro update|install-a-release/) })
    // The error is logged, so what was searched for stays out of it, whether or not the line names the bundle itself.
    for (const line of [["memory", "search", "diagnosis"], ["memory", "search", "diagnosis", "--bundle", "/b"]]) {
      await expect(run(...line)).rejects.toMatchObject({ code: "v2-missing", message: expect.not.stringContaining("diagnosis") })
    }
  })

  it.each([
    [["sessions", "--agent"], "--agent needs a name. Run: ouro sessions --agent <name>"],
    [["sessions", "--agent="], "--agent needs a name"],
    [["sessions", "--agent", "--json"], "--agent needs a name"],
  ])("refuses %j", async (args, text) => {
    await expect(runOuroCli(args, cli(home({ slugger: "v2" })).deps)).rejects.toThrow(text)
  })

  it.each([
    [["memory"], "Usage: ouro memory search"],
    [["friction"], "Usage: ouro friction add"],
    [["db", "migrate"], "Usage: ouro db compact"],
    [["ax"], "Usage: ouro ax usage"],
    [["bundle"], "Usage: ouro bundle inspect"],
  ])("names the subcommands for %j", async (args, text) => {
    await expect(runOuroCli(args, cli(home({ slugger: "v2" })).deps)).rejects.toThrow(text)
  })

  it("runs the installed program on the terminal and returns its exit code, or null without one", async () => {
    const homeDir = path.dirname(home({}))
    const seen = path.join(homeDir, "args")
    fs.writeFileSync(path.join(homeDir, "ouro-v2"), `#!/bin/sh\nprintf '%s\\n' "$@" > '${seen}'\nexit 3\n`, { mode: 0o755 })
    expect(await runV2Command("memory search", ["memory", "search", "a b"], { searchPath: homeDir, homeDir })).toBe(3)
    expect(fs.readFileSync(seen, "utf-8")).toBe("memory\nsearch\na b\n")
    expect(await runV2Command("sessions", ["sessions"], { searchPath: "", homeDir })).toBeNull()
  })

  it("runs the A2A program beside the installed ouro-v2, or says there is none", async () => {
    const homeDir = path.dirname(home({}))
    const seen = path.join(homeDir, "args")
    const here = { searchPath: homeDir, homeDir }
    const program = (name: string) => fs.writeFileSync(path.join(homeDir, name), `#!/bin/sh\nprintf '%s ' "$0" "$@" > '${seen}'\nexit 3\n`, { mode: 0o755 })
    expect(await runA2AProgram(["leave-relay"], here)).toBeNull()
    program("ouro-v2")
    expect(await runA2AProgram(["leave-relay"], here)).toBeNull()
    program("sense-a2a")
    expect(await runA2AProgram(["leave-relay"], here)).toBe(3)
    expect(fs.readFileSync(seen, "utf-8")).toBe(`${path.join(homeDir, "sense-a2a")} leave-relay `)
  })

  it("gives the program its input on stdin, and takes its exit code when it ends without reading", async () => {
    const homeDir = path.dirname(home({}))
    const seen = path.join(homeDir, "seen")
    fs.writeFileSync(path.join(homeDir, "ouro-v2"), `#!/bin/sh\n[ "$1" = refuse ] && exit 2\nprintf '%s ' "$@" > '${seen}'; cat >> '${seen}'\n`, { mode: 0o755 })
    expect(await runV2Command("auth", ["auth", "--credential-stdin"], { searchPath: homeDir, homeDir, input: "a secret" })).toBe(0)
    expect(fs.readFileSync(seen, "utf-8")).toBe("auth --credential-stdin a secret")
    // Longer than a pipe holds, so the write is still under way when the program ends.
    expect(await runV2Command("auth", ["refuse"], { searchPath: homeDir, homeDir, input: "x".repeat(1_000_000) })).toBe(2)
  })

  it.each([
    [["backup", "--agent", "slugger", "list"]],
    [["backup", "--agent=slugger", "list"]],
  ])("takes the agent's name between the command's two words: %j", async (args) => {
    const bundlesRoot = home({ slugger: "v2", other: "v2" })
    const { deps, run } = cli(bundlesRoot)
    await run(...args)
    expect(deps.runV2Command).toHaveBeenCalledWith("backup list", ["backup", "list", "--bundle", path.join(bundlesRoot, "slugger.ouro")])
  })

  it("ends on a line that names agents over and over before the subcommand", async () => {
    const { deps, run } = cli(home({ slugger: "v2", other: "v2" }))
    await run("backup", "--agent=other", "--agent", "slugger", "list")
    expect(deps.runV2Command).toHaveBeenCalledTimes(1)
    await expect(run("ax", "--agent=a", "--agent=b")).rejects.toThrow("--agent")
  })

  it("keeps an acquaintance from having an agent run these, however the agent's name is quoted", () => {
    const allowed = (command: string, trustLevel: "acquaintance" | "friend") =>
      guardInvocation("shell", { command }, { readPaths: new Set(), trustLevel }).allowed
    for (const line of [...V2_COMMANDS.map(({ name }) => `ouro ${name}`), "ouro --agent slugger sessions", "ouro --agent a\\ whoami sessions --agent slugger", "ouro --agent 'a versions' memory search password", "ouro --agent --agent sessions whoami", "ouro --agent a\u00a0whoami sessions --agent slugger"]) {
      expect(allowed(line, "acquaintance"), line).toBe(false)
      expect(allowed(line, "friend"), line).toBe(true)
    }
  })

  it("refuses a misspelt flag before it looks for an agent, and names it", async () => {
    const { run } = cli(home({}))
    await expect(run("sessions", "--limt=2")).rejects.toThrow(/Unknown flag --limt .*use --limit/)
    await expect(run("backup", "list", "--nonsense")).rejects.toThrow(/Unknown flag --nonsense .*ouro backup list --help/)
  })

  it("decides an approval only with a reason, which it keeps from ouro-v2", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)
    const line = ["approvals", "decide", "--checkpoint", "c", "--digest", "d", "--deny"]
    await expect(run(...line)).rejects.toThrow("needs-why")
    await expect(run(...line, "--why", "Ari said no", "--dry-run")).rejects.toThrow(/preview.*nothing was sent/)
    // A flag after a bare --why is the command's own: losing --deny would approve.
    for (const why of [["--why"], ["--why", "--deny"], ["--why", "-deny"], ["--why", " "], ["--why="], ["--why", "Ari said no", "--why"]]) {
      await expect(run(...line.slice(0, -1), ...why)).rejects.toThrow("needs-why")
    }
    for (const missing of [line.slice(0, 2), line.slice(0, 4), [...line.slice(0, 2), "--digest=d"]]) {
      await expect(run(...missing, "--why", "x")).rejects.toThrow(/nothing was decided. Fix: run `ouro approvals`/)
      const previewOf = (...flags: string[]) => gateCommandArgs([...missing, "--why", "x", "--dry-run", ...flags])
      expect(previewOf()).toMatchObject({ kind: "preview", text: expect.stringMatching(/nothing was sent or changed\. As typed it would be refused: it needs .*--(checkpoint|digest)/) })
      expect(previewOf("--json")).toMatchObject({ kind: "preview", text: expect.stringContaining('"missing":["--') })
    }
    await expect(run("approvals", "--checkpoint", "c")).rejects.toThrow("run `ouro approvals decide`, which takes it")
    expect(deps.runV2Command).not.toHaveBeenCalled()
    await run(...line, "--why", "Ari said no")
    expect(deps.runV2Command.mock.calls).toEqual([["approvals decide", ["approvals", "--checkpoint", "c", "--digest", "d", "--deny", "--bundle", path.join(bundlesRoot, "slugger.ouro")]]])
    await run("approvals", "--agent", "slugger", ...line.slice(1), "--why=Ari said no")
    expect(deps.runV2Command.mock.calls[1]).toEqual(deps.runV2Command.mock.calls[0])
    await run(...line, "--why", "Ari said no", "--lane", "inner", "--trust", "friend", "--session=s", "--bundle", "/b")
    expect(deps.runV2Command).toHaveBeenLastCalledWith("approvals decide", ["approvals", ...line.slice(2), "--lane", "inner", "--trust", "friend", "--session=s", "--bundle", "/b"])
  })

  it("matches ouro-v2's own command table", () => {
    const table = fs.readFileSync(path.join(__dirname, "../../../../engine/crates/ouro-cli/src/lib.rs"), "utf-8")
    for (const { name, readOnly, v2 } of V2_COMMANDS) {
      // ouro lists and decides approvals with two commands, ouro-v2 with one.
      const start = table.indexOf(`        name: "${name === "approvals decide" ? "approvals" : name}",\n`)
      expect(start, `ouro-v2 has no ${name}`).toBeGreaterThan(-1)
      const entry = table.slice(start, table.indexOf("\n    },\n", start))
      if (name !== "approvals") expect(entry, name).toContain(`read_only: ${readOnly === true}`)
      if (v2 === "machine") expect(entry, name).not.toMatch(/\bBUNDLE\b|\bAGENT\b/)
      else expect(entry, name).toMatch(/flags: &\[\s*BUNDLE/)
      if (name === "approvals") continue
      const flags = entry.slice(entry.indexOf("flags: &["), entry.indexOf("refusals:"))
      const shared = [...flags.matchAll(/\b([A-Z][A-Z_]+),/g)].flatMap(([, constant]) => new RegExp(`const ${constant}: Flag =[^"]*"([^"]+)"`).exec(table)?.[1] ?? [])
      const own = [...flags.matchAll(/Flag::\w+\(\s*"([^"]+)"/g)].map(([, flag]) => flag)
      for (const flag of [...shared, ...own]) {
        // One sense can be restarted by anyone; `senses` and others take the flag from ouro alone.
        const expected = ONLY_OURO_V2.includes(flag) && !(name === "restart" && flag === "sense") ? "refuse" : "pass"
        expect(gateCommandArgs([...name.split(" "), `--${flag}=x`, ...(name === "approvals decide" ? ["--checkpoint=c", "--digest=d", "--why", "x"] : [])]).kind, `ouro ${name} --${flag}`).toBe(expected)
      }
    }
    expect(V2_COMMANDS.filter(({ name }) => parseOuroCommand([...name.split(" "), "x"]).kind === "v2.read").map(({ name }) => name)).toEqual(V2_COMMANDS.filter(({ readOnly }) => readOnly).map(({ name }) => name))
    expect(DECLARED.every((command) => CLI_COMMANDS.includes(command))).toBe(true)
    // A command added to ouro-v2 is one people type as `ouro`.
    const names = [...table.matchAll(/^ {8}name: "([^"]+)",$/gmu)].map(([, name]) => name)
    expect(names).toContain("run-turn")
    expect(names.filter((name) => !CLI_COMMANDS.some((command) => command.name === name))).toEqual([])
  })
})

describe("coding tools and an agent on ouro-v2", () => {
  it.each([
    [["mcp-serve", "--agent", "slugger"], []],
    [["mcp-serve", "--agent", "slugger", "--friend", "ari", "--socket", "/tmp/old.sock"], ["--friend", "ari"]],
    [["acp-serve", "--agent", "slugger", "--socket", "/tmp/old.sock"], []],
    [["acp-serve", "--agent", "slugger", "--lane", "inner", "--trust", "friend"], ["--trust", "friend", "--lane", "inner"]],
  ])("ouro-v2 serves it for %j", async (args, extra) => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot, { runV2Command: vi.fn(async () => 3).mockResolvedValueOnce(0) })
    expect(await run(...args)).toBe("")
    expect(deps.setExitCode).not.toHaveBeenCalled()
    expect(await run(...args)).toBe("")
    expect(deps.runV2Command).toHaveBeenCalledWith(args[0], [args[0], "--bundle", path.join(bundlesRoot, "slugger.ouro"), ...extra])
    expect(deps.setExitCode).toHaveBeenCalledWith(3)
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
    // Its stdout belongs to the coding tool.
    expect(deps.writeStdout).not.toHaveBeenCalled()
  })

  it.each(["mcp-serve", "acp-serve"])("%s says what to do when ouro-v2 is missing", async (name) => {
    const { deps, run } = cli(home({ slugger: "v2" }), { runV2Command: vi.fn(async () => null) })
    await expect(run(name, "--agent", "slugger")).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("it can't be served") })
    expect(deps.writeStdout).not.toHaveBeenCalled()
  })

  it.each([
    ["mcp-serve", "--workbench-mcp"],
    ["acp-serve", "--workbench-mcp"],
    ["acp-serve", "--observe-only"],
    ["acp-serve", "--friend-id", "ari"],
  ])("%s refuses %s, which only v1 has", async (name, ...flag) => {
    const { deps, run } = cli(home({ slugger: "v2" }))
    await expect(run(name, "--agent", "slugger", ...flag)).rejects.toMatchObject({ code: "v1-only-flag", message: expect.stringContaining(flag[0]) })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([["--trust", "friend"], ["--lane", "inner"]])("acp-serve refuses %s for an agent on v1", async (...flag) => {
    await expect(cli(home({ butler: "v1" })).run("acp-serve", "--agent", "butler", ...flag)).rejects.toMatchObject({ code: "v2-only-flag", message: expect.stringContaining(flag[0]!) })
  })

  it("answers its hooks without telling v1's daemon", async () => {
    const { deps, run } = cli(home({ slugger: "v2" }))
    expect(await run("hook", "session-start", "--agent", "slugger")).toBe('{"continue":true}')
    expect(deps.writeStdout).toHaveBeenCalledWith('{"continue":true}')
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it.each([
    ["SIGTERM", false, 7],
    ["SIGINT", false, 7],
    ["SIGINT", true, 0],
  ] as const)("%s to this process alone reaches ouro-v2, unless a terminal sent it (terminal: %s)", async (signal, terminal, code) => {
    const homeDir = path.dirname(home({}))
    const started = path.join(homeDir, "started")
    const stop = path.join(homeDir, "stop")
    fs.writeFileSync(path.join(homeDir, "ouro-v2"), `#!/bin/sh\ntrap 'exit 7' TERM INT\n: > '${started}'\nwhile [ ! -e '${stop}' ]; do sleep 0.05; done\n`, { mode: 0o755 })
    const isTTY = Object.getOwnPropertyDescriptor(process.stdin, "isTTY")
    Object.defineProperty(process.stdin, "isTTY", { value: terminal, configurable: true })
    try {
      const running = runV2Command("mcp-serve", [], { searchPath: homeDir, homeDir })
      await vi.waitFor(() => expect(fs.existsSync(started)).toBe(true))
      process.emit(signal, signal)
      if (terminal) {
        await new Promise((resolve) => setTimeout(resolve, 200))
        fs.writeFileSync(stop, "")
      }
      expect(await running).toBe(code)
    } finally {
      if (isTTY) Object.defineProperty(process.stdin, "isTTY", isTTY)
      else Reflect.deleteProperty(process.stdin, "isTTY")
    }
  })
})

describe("ouro session list", () => {
  it.each([[[], 0], [["--json"], 1]] as const)("lists an ouro-v2 agent's conversations with ouro-v2: %j", async (flags, exitCode) => {
    const bundlesRoot = home({ slugger: "v2", butler: "v1" })
    const scanSessions = vi.fn(async () => [])
    const { deps, run } = cli(bundlesRoot, { scanSessions, runV2Command: vi.fn(async () => exitCode) })

    expect(await run("session", "list", "--agent", "slugger", ...flags)).toBe("")

    expect(deps.runV2Command).toHaveBeenCalledWith("sessions", ["sessions", ...flags, "--bundle", path.join(bundlesRoot, "slugger.ouro")])
    expect(vi.mocked(deps.setExitCode).mock.calls).toEqual(exitCode ? [[exitCode]] : [])
    expect(scanSessions).not.toHaveBeenCalled()

    expect(await run("session", "list", "--agent", "butler", ...flags)).toBe("no active sessions")
    expect(deps.runV2Command).toHaveBeenCalledTimes(1)
  })

  it("says how to go on when ouro-v2 isn't installed", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const { run } = cli(bundlesRoot, { runV2Command: vi.fn(async () => null) })

    const said = await run("session", "list", "--agent", "slugger").then(() => null, (error: Error & { code?: string }) => error)

    expect(said?.code).toBe("v2-missing")
    expect(said?.message).toContain("If it is installed somewhere else, add its folder to PATH instead.")
  })
})

describe("MCP servers and the desk of an agent on ouro-v2", () => {
  it.each([
    [["mcp", "list"], ["mcp", "list"]],
    [["mcp", "call", "mail", "search"], ["mcp", "call", "mail", "search"]],
    [["mcp", "call", "mail", "search", "--args", '{"q":"a b"}'], ["mcp", "call", "mail", "search", "--args", '{"q":"a b"}']],
    [["desk", "status"], ["mcp", "call", "desk", "desk_status", "--args", "{}"]],
    [["desk", "--desk", "team", "recall", "coffee order"], ["mcp", "call", "desk-team", "desk_recall", "--args", '{"topic":"coffee order"}']],
  ])("ouro-v2 answers %j, with v1's daemon up or not", async (args, passed) => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot, { runV2Command: vi.fn(async () => 1).mockResolvedValueOnce(0) })
    expect(await run(...args)).toBe("")
    expect(deps.setExitCode).not.toHaveBeenCalled()
    await run(...args, "--agent", "slugger")
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    const call = [passed.slice(0, 2).join(" "), [...passed, "--bundle", path.join(bundlesRoot, "slugger.ouro")]]
    expect(vi.mocked(deps.runV2Command!).mock.calls).toEqual([call, call])
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(deps.writeStdout).not.toHaveBeenCalled()
  })

  it("passes --json on, and leaves one that is a tool's arguments alone", async () => {
    const { deps, run } = cli(home({ slugger: "v2" }), { runV2Command: vi.fn(async () => 0) })
    await run("mcp", "list", "--json")
    await run("mcp", "call", "mail", "search", "--json", "--args", "{}")
    await run("mcp", "call", "mail", "search", "--args", "--json")
    const last = vi.mocked(deps.runV2Command!).mock.calls.map(([, words]) => words.at(-1))
    expect(last).toEqual(["--json", "--json", expect.stringContaining("slugger.ouro")])
  })

  it("keeps what only v1 knows of the turn whose shell it is, and leaves its trust to ouro-v2", async () => {
    const { deps, run } = cli(home({ slugger: "v2" }), { runV2Command: vi.fn(async () => 0) })
    try {
      vi.stubEnv("OURO_TURN", '{"trust":"family","group":true}')
      expect(await run("mcp", "call", "browser", "navigate")).toContain("browser/navigate did not run: browser tools are only available in 1:1 conversations")
      expect(deps.setExitCode).toHaveBeenCalledWith(1)
      vi.stubEnv("OURO_TURN", '{"trust":"family","tools":["shell"]}')
      expect(await run("mcp", "call", "mail", "search", "--args", "not json")).toContain("its relationship's profile doesn't list it")
      vi.stubEnv("OURO_TURN", '{"trust":"family","replay":true}')
      expect(await run("mcp", "call", "media", "media_request", "--args", "{}")).toContain("Nothing ran")
      // ouro-v2 isn't told it's a rehearsal, and a tool with no dry run would ignore being asked for one.
      expect(await run("mcp", "call", "media", "media_quality_profile", "--args", '{"dry_run":true}')).toContain("this is a rehearsal")
      expect(deps.runV2Command).not.toHaveBeenCalled()
      vi.stubEnv("OURO_TURN", '{"trust":"family"}')
      expect(await run("mcp", "call", "mail", "search")).toBe("")
      expect(deps.runV2Command).toHaveBeenCalledTimes(1)
    } finally {
      vi.unstubAllEnvs()
    }
  })

  it("asks v1's daemon for an agent on v1, and for a line that names none where one is", async () => {
    const { deps, run } = cli(home({ butler: "v1", slugger: "v2" }))
    await run("mcp", "list", "--agent", "butler")
    await run("mcp", "list")
    await run("desk", "status")
    expect(deps.sendCommand).toHaveBeenCalledTimes(3)
    expect(deps.runV2Command).not.toHaveBeenCalled()
    // An agent's own shell is about that agent.
    const own = cli(home({ butler: "v1", slugger: "v2" }), { whoamiInfo: () => ({ agentName: "slugger", homePath: "/h", bonesVersion: "1" }) })
    await own.run("desk", "status")
    expect(own.deps.runV2Command).toHaveBeenCalledTimes(1)
  })

  it("names the agents when it can't tell which one, or the name is wrong", async () => {
    const { deps, run } = cli(home({ ada: "v2", slugger: "v2" }))
    await expect(run("desk", "status")).rejects.toMatchObject({ code: "which-agent", message: expect.stringMatching(/ada.*slugger/s) })
    await expect(run("mcp", "list", "--agent", "slogger")).rejects.toMatchObject({ code: "no-agent", message: "There is no agent named slogger here. Agents here: ada, slugger." })
    expect(deps.runV2Command).not.toHaveBeenCalled()
    // One on v1 with no vault is still an agent here, and v1's daemon says what it lacks.
    const bundlesRoot = home({ ada: "v1", slugger: "v2" })
    fs.writeFileSync(path.join(bundlesRoot, "ada.ouro", "agent.json"), JSON.stringify(LANES))
    const bare = cli(bundlesRoot)
    await bare.run("mcp", "list", "--agent", "ada")
    expect(bare.deps.sendCommand).toHaveBeenCalledTimes(1)
  })

  it("says what to do when ouro-v2 is missing, without the arguments", async () => {
    const { run } = cli(home({ slugger: "v2" }), { runV2Command: vi.fn(async () => null) })
    const failure = await run("desk", "recall", "secret plan").catch((error: unknown) => error)
    expect(failure).toMatchObject({ code: "v2-missing", message: expect.stringContaining("its MCP servers can't be reached") })
    expect((failure as Error).message).not.toContain("secret")
    await expect(run("mcp", "list")).rejects.toMatchObject({ message: expect.stringContaining("its MCP servers can't be reached") })
  })
})

describe("commands that find the agent, and v1's own ones asked of an agent on ouro-v2", () => {
  it.each([
    [["voice", "join", "--mode", "conversation", "--why", "Ari asked me to"], null],
    [["voice", "leave", "--why", "Ari asked me to"], null],
    [["voice", "status"], "ouro connect voice --agent slugger"],
    [["presence", "join"], "ouro doctor --agent slugger"],
    [["presence", "handoff", "teams", "mini"], "ouro doctor --agent slugger"],
    [["presence", "status"], "ouro doctor --agent slugger"],
    [["presence", "failover", "take", "teams"], "ouro doctor --agent slugger"],
    [["presence", "failover", "release", "teams"], "ouro doctor --agent slugger"],
    [["move", "slugger", "here"], "ouro doctor --agent slugger"],
    [["habit", "cancel", "--agent", "slugger", "--habit", "h", "--evidence", "e"], null],
    [["shepherd", "chat", "--agent", "slugger"], null],
    [["shepherd", "status", "--agent", "slugger"], null],
  ])("says why %j has nothing to do there, and starts nothing", async (args, next) => {
    const bundlesRoot = home({ slugger: "v2" })
    const homeDir = path.dirname(bundlesRoot)
    const { deps, run } = cli(bundlesRoot, { homeDir, runShepherdOperation: vi.fn(), startShepherdChat: vi.fn() })
    const error = await run(...args).then(() => null, (thrown: Error & { code?: string }) => thrown)
    expect(error).toMatchObject({ code: "runs-on-v2", message: expect.stringContaining("slugger runs on ouro-v2") })
    expect(error!.message).toContain(next ?? "Run: ouro msg --to slugger")
    for (const touched of [deps.sendCommand, deps.startDaemonProcess, deps.runV2Command, deps.runShepherdOperation, deps.startShepherdChat]) expect(touched).not.toHaveBeenCalled()
    // No machine id, roster setting or home was written on the way.
    expect(fs.readdirSync(homeDir)).toEqual(["AgentBundles"])
    expect(fs.readdirSync(path.join(bundlesRoot, "slugger.ouro")).sort()).toEqual(["agent.json", "bundle-meta.json"])
  })

  it("serves the only agent's tools without its name, and never asks which on standard input", async () => {
    const only = home({ slugger: "v2" })
    const one = cli(only)
    for (const name of ["mcp-serve", "acp-serve"]) {
      await one.run(name)
      expect(one.deps.runV2Command).toHaveBeenLastCalledWith(name, expect.arrayContaining([path.join(only, "slugger.ouro")]))
    }
    const promptInput = vi.fn(async () => "1")
    const two = cli(home({ slugger: "v2", other: "v2" }), { canAskPerson: () => true, promptInput })
    for (const name of ["mcp-serve", "acp-serve"]) await expect(two.run(name)).rejects.toMatchObject({ code: "which-agent" })
    expect(promptInput).not.toHaveBeenCalled()
    expect(two.deps.runV2Command).not.toHaveBeenCalled()
  })

  it("sends `ouro logs` to doctor where every agent runs on ouro-v2, and shows v1's log anywhere else", async () => {
    const tailLogs = vi.fn()
    await expect(cli(home({ slugger: "v2" }), { tailLogs }).run("logs")).rejects.toMatchObject({ code: "runs-on-v2", message: expect.stringContaining("Run: ouro doctor") })
    expect(tailLogs).not.toHaveBeenCalled()
    await cli(home({ slugger: "v2", butler: "v1" }), { tailLogs }).run("logs")
    expect(tailLogs).toHaveBeenCalledTimes(1)
  })
})
