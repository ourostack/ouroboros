// `ouro connect teams` for an agent on ouro-v2 on a Mac, where ouro-v2 sets the bot up itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const store = vi.hoisted(() => {
  const missing = { ok: false, reason: "missing", itemPath: "x", error: "missing" } as Record<string, unknown>
  return { missing, vault: missing, here: missing }
})
vi.mock("../../../heart/runtime-credentials", async (original) => ({
  ...await original<Record<string, unknown>>(),
  refreshRuntimeCredentialConfig: vi.fn(async () => store.vault),
  refreshMachineRuntimeCredentialConfig: vi.fn(async () => store.here),
}))
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

const platform = Object.getOwnPropertyDescriptor(process, "platform")!
let dir = ""
let root = ""

function on(value: string): void {
  Object.defineProperty(process, "platform", { ...platform, value })
}

function agentJson(more: Record<string, unknown> = {}): void {
  const lane = { provider: "minimax", model: "M3" }
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, outward: lane, inner: lane, ...more }))
}

/** A launchd job on this Mac that listens for `agent`, under any name. */
function job(name: string, agent = "ada", program = "sense-teams"): void {
  const jobs = path.join(dir, "Library", "LaunchAgents")
  fs.mkdirSync(jobs, { recursive: true })
  fs.writeFileSync(path.join(jobs, name), `<string>/bin/${program}</string><string>/x/${agent}.ouro/state/sense.sock</string>`)
}

beforeEach(() => {
  on("darwin")
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-teams-v2-"))
  root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(root, { recursive: true })
  agentJson()
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  store.vault = store.missing
  store.here = store.missing
})

afterEach(() => {
  vi.unstubAllEnvs()
  Object.defineProperty(process, "platform", platform)
  fs.rmSync(dir, { recursive: true, force: true })
})

/** A Mac where these senses are on, and doctor says `sense` of the first. */
function mac(ids: string[] = [], sense?: { ok: boolean; code: string; says: string; fix?: string; runs_on?: string }, over: Partial<OuroCliDeps> = {}) {
  const captureV2Command = vi.fn(async ([name]: string[]) => {
    const data = name === "senses" ? { senses: ids.map((id) => ({ id, enabled: true })) }
      : name === "doctor" ? { senses: sense ? [{ sense: ids[0], runs_on: null, ...sense }] : [] }
        : name === "auth" ? { configured: true }
          : { lanes: [{ lane: "outward", provider: "minimax", model: "M3", answered_ms: 1, error: null }] }
    return { exitCode: 0, stdout: JSON.stringify({ data }), stderr: "" }
  })
  const runV2Command = vi.fn(async (_name: string, _args: string[], _options?: { input?: string }): Promise<number | null> => 0)
  const deps = {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot: path.join(dir, "AgentBundles"),
    homeDir: dir,
    sendCommand: vi.fn(async () => ({ ok: true })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => ""),
    canAskPerson: () => true,
    promptInput: vi.fn(async (question: string) => question.startsWith("Application") ? ` ${APP} ` : ` ${TENANT} `),
    promptSecret: vi.fn(async () => " typed "),
    setExitCode: vi.fn(),
    captureV2Command,
    runV2Command,
    ...over,
  } as unknown as OuroCliDeps
  const connect = async (...args: string[]) => {
    const gated = gateCommandArgs(["connect", ...args, "--agent", "ada"], false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  const handed = () => runV2Command.mock.calls.map(([, args, options]) => {
    expect(args.slice(0, 3)).toEqual(["senses", "--connect", "teams"])
    expect(args.slice(-2)).toEqual(["--bundle", root])
    return [args.slice(3, -2).join(" "), options!.input]
  })
  return { deps, connect, handed }
}

const APP = "11111111-2222-3333-4444-555555555555"
const TENANT = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
const alone = { canAskPerson: () => false }
const cutOff = { ok: false, code: "sense_disconnected", says: "sense-teams isn't connected" }
const works = { ok: true, code: "sense_ok", says: "last heard 2m ago" }
const bot = `--app-id ${APP} --allowed-tenant ${TENANT}`
const said = (deps: OuroCliDeps) => vi.mocked(deps.writeStdout).mock.calls.flat().join("\n")

function onV1(teams: Record<string, unknown> | undefined, more: Record<string, unknown> = {}): void {
  agentJson({ senses: { teams: { enabled: true } }, vault: {} })
  store.vault = { ok: true, itemPath: "x", revision: "1", updatedAt: "", config: { teams, ...more } }
}

describe("ouro connect teams on ouro-v2", () => {
  it("says who can write to the agent, then asks for the bot and leaves the rest to ouro-v2", async () => {
    const typed = mac()
    expect(await typed.connect("teams")).toBe("")
    expect(typed.handed()).toEqual([[`--listen 127.0.0.1:18791 ${bot}`, "typed"]])
    expect(said(typed.deps)).toMatch(/everyone in the organisation can write to ada .*ouro friend link ada --friend <id> --provider aad/)
    expect(vi.mocked(typed.deps.writeStdout).mock.invocationCallOrder[0]).toBeLessThan(vi.mocked(typed.deps.promptInput!).mock.invocationCallOrder[0]!)
  })

  it("takes the whole bot from a program", async () => {
    const file = path.join(dir, "secret")
    fs.writeFileSync(file, "filed\n")
    const filed = mac([], undefined, alone)
    await filed.connect("teams", "--app-id", APP, "--tenant", TENANT, "--api-key-file", file, "--port", "19000", "--public-url", "https://a.example/")
    expect(filed.handed()).toEqual([[`--listen 127.0.0.1:19000 ${bot} --public-url https://a.example`, "filed"]])

    for (const some of [[], ["--app-id", APP, "--tenant", TENANT], ["--app-id", APP, "--api-key-file", file], ["--tenant", TENANT, "--api-key-file", file]]) {
      const short = mac([], undefined, alone)
      await expect(short.connect("teams", ...some)).rejects.toMatchObject({
        code: "needs-terminal", message: expect.stringMatching(/run: ouro connect teams --agent ada --app-id <id> --tenant <id> --api-key-file <path, or \/dev\/stdin>$/),
      })
      expect(short.handed()).toEqual([])
    }
    agentJson({ vault: {} })
    store.vault = { ok: false, reason: "unavailable", itemPath: "x", error: "it is locked." }
    await expect(mac([], undefined, alone).connect("teams")).rejects.toThrow("can't be read: it is locked. To use those: ouro vault unlock --agent ada")
  })

  it("changes only what is given once it is set up", async () => {
    agentJson({ senses: { teams: { enabled: true, listen: "127.0.0.1:18777" } }, vault: {} })
    store.vault = { ok: true, itemPath: "x", revision: "1", updatedAt: "", config: { teams: { clientId: "old", clientSecret: "old", tenantId: "old" } } }
    job("bot.ouro.v2.ada.teams.plist")
    const moved = mac(["teams"], works, alone)
    await moved.connect("teams", "--public-url", "https://b.example")
    expect(moved.handed()).toEqual([["--listen 127.0.0.1:18777 --public-url https://b.example", ""]])
    // The person's own home is where launchd's jobs are when nothing says otherwise.
    vi.stubEnv("HOME", dir)
    vi.stubEnv("USERPROFILE", dir)
    const home = mac(["teams"], works, { ...alone, homeDir: undefined })
    await home.connect("teams", "--public-url", "https://b.example")
    expect(home.handed()).toEqual(moved.handed())
    // Another bot, or a secret that ran out, needs a new one, so a person is always asked.
    const another = mac(["teams"], works)
    await another.connect("teams", "--app-id", APP)
    expect(another.handed()).toEqual([[`--listen 127.0.0.1:18777 --app-id ${APP}`, "typed"]])
    const port = mac(["teams"], works, alone)
    await port.connect("teams", "--port", "18778")
    expect(port.handed()).toEqual([["--listen 127.0.0.1:18778", ""]])

    // Return leaves ouro-v2 the secret it has.
    const broken = mac(["teams"], cutOff, { promptSecret: vi.fn(async () => "") })
    await broken.connect("teams")
    expect(broken.handed()).toEqual([["--listen 127.0.0.1:18777", ""]])
    expect(vi.mocked(broken.deps.promptSecret!).mock.calls[0]![0]).toContain("Return to keep the one it has.")
    expect(said(broken.deps)).not.toContain("organisation")
  })

  it("goes on with the bot it had on v1", async () => {
    onV1({ clientId: APP, clientSecret: "from v1", tenantId: TENANT })
    const kept = mac(["teams"], cutOff, alone)
    await kept.connect("teams")
    expect(kept.handed()).toEqual([[`--listen 127.0.0.1:3978 ${bot}`, "from v1"]])
    expect(said(kept.deps)).toContain("For a new secret, add --api-key-file")

    // A secret that ran out can be typed over; Return keeps it.
    for (const [answer, secret] of [["", "from v1"], ["new", "new"]] as const) {
      const asked = mac(["teams"], cutOff, { promptSecret: vi.fn(async () => answer) })
      await asked.connect("teams")
      expect(asked.handed()).toEqual([[`--listen 127.0.0.1:3978 ${bot}`, secret]])
      expect(asked.deps.promptInput).not.toHaveBeenCalled()
      expect(vi.mocked(asked.deps.promptSecret!).mock.calls[0]![0]).toContain("the one it had on v1.")
    }

    // Its secret is no good to another bot.
    const other = mac(["teams"], cutOff, alone)
    await expect(other.connect("teams", "--app-id", TENANT)).rejects.toMatchObject({ code: "needs-terminal" })

    onV1({ clientId: APP, clientSecret: "from v1", tenantId: TENANT }, { teamsChannel: { port: 4001 } })
    const shared = mac(["teams"], cutOff, alone)
    await shared.connect("teams")
    expect(shared.handed()[0]![0]).toContain("127.0.0.1:4001 ")
    store.here = { ok: true, itemPath: "x", revision: "1", updatedAt: "", config: { teamsChannel: { port: 4002 } } }
    const here = mac(["teams"], cutOff, alone)
    await here.connect("teams")
    expect(here.handed()[0]![0]).toContain("127.0.0.1:4002 ")

    expect((await mac(["teams"], cutOff, alone).connect()).replace(/\s+/g, " ")).toMatch(/Teams .{0,20}needs attention On, from v1 or another Mac, and not set up here yet\. run: ouro connect teams --agent ada/)

    onV1(undefined)
    const none = mac(["teams"], cutOff)
    await none.connect("teams")
    expect(none.handed()).toEqual([[`--listen 127.0.0.1:18791 ${bot}`, "typed"]])
    agentJson({ vault: {} })
    store.vault = store.missing
    const empty = mac()
    await empty.connect("teams")
    expect(empty.handed()).toEqual([[`--listen 127.0.0.1:18791 ${bot}`, "typed"]])
  })

  it("asks for the whole bot on a Mac that has none, whatever agent.json says from another", async () => {
    agentJson({ senses: { teams: { enabled: true, listen: "127.0.0.1:18777" } } })
    job("bot.ouro.v2.bob.teams.plist", "bob")
    job("bot.ouro.v2.ada.a2a.plist", "ada", "sense-a2a")
    job("notes.txt")
    const second = mac(["teams"], cutOff)
    await second.connect("teams")
    expect(second.handed()).toEqual([[`--listen 127.0.0.1:18777 ${bot}`, "typed"]])
    expect(vi.mocked(second.deps.promptSecret!).mock.calls[0]![0]).not.toContain("Return")
    await expect(mac(["teams"], cutOff, alone).connect("teams")).rejects.toMatchObject({ code: "needs-terminal" })

    // One set up by hand, under any name, has only stopped.
    agentJson({ senses: { teams: { enabled: true } } })
    job("mine.plist")
    const menu = (await mac(["teams"], cutOff, alone).connect()).replace(/\s+/g, " ")
    expect(menu).toContain("run: ouro repair --agent ada")
    expect(menu).not.toContain("not set up here")
  })

  it("stops when the vault that has its v1 bot and port can't be read", async () => {
    agentJson({ senses: { teams: { enabled: true } }, vault: {} })
    store.vault = { ok: false, reason: "unavailable", itemPath: "x", error: "it is locked." }
    const locked = mac(["teams"], cutOff)
    await expect(locked.connect("teams", "--app-id", APP, "--tenant", TENANT)).rejects.toMatchObject({
      code: "v1-vault-unread", message: expect.stringMatching(/it is locked\. Nothing was changed\. Run: ouro vault unlock --agent ada\n.*--port 18791/),
    })
    expect(locked.handed()).toEqual([])
    const anew = mac(["teams"], cutOff)
    await anew.connect("teams", "--port", "18791")
    expect(anew.handed()).toEqual([[`--listen 127.0.0.1:18791 ${bot}`, "typed"]])
  })

  it("asks for nothing when it works, and offers it in the menu when it is off", async () => {
    const here = mac(["teams"], works)
    expect(await here.connect("teams")).toBe("Teams is set up. last heard 2m ago. To give it a new client secret, run: ouro connect teams --agent ada --api-key-file <path, or /dev/stdin>")
    expect(here.handed()).toEqual([])
    const menu = (await mac([], undefined, alone).connect()).replace(/\s+/g, " ")
    expect(menu).toMatch(/Teams ◌ not attached Off\. It needs a bot .*run: ouro connect teams --agent ada/)
  })

  it("refuses its flags where they do nothing", async () => {
    const parse = (...args: string[]) => () => parseOuroCommand(["connect", ...args])
    expect(parse("a2a", "--app-id", APP)).toThrow("--app-id and --tenant require `ouro connect teams`")
    expect(parse("imessage", "--tenant", TENANT)).toThrow("--app-id and --tenant require `ouro connect teams`")
    expect(parse("imessage", "--public-url", "https://a.example")).toThrow("--public-url requires `ouro connect a2a`, `ouro connect teams` or `ouro connect voice`")
    expect(parse("teams", "--host", "::1")).toThrow("--host requires `ouro connect a2a`")

    const flags = [["--app-id", APP], ["--tenant", TENANT], ["--port", "1"], ["--public-url", "https://a.example"]] as const
    on("linux")
    for (const [flag, value] of flags) {
      await expect(mac().connect("teams", flag, value)).rejects.toMatchObject({ code: "v1-only-flag", message: expect.stringContaining(flag) })
    }
    fs.writeFileSync(path.join(root, "bundle-meta.json"), "{}")
    for (const [flag, value] of flags) {
      await expect(mac().connect("teams", flag, value)).rejects.toMatchObject({ code: "usage", message: expect.stringContaining(`${flag} works only for agents that run on ouro-v2`) })
    }
  })
})
