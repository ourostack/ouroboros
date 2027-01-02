// `ouro connect` for an agent that runs on ouro-v2, and `connect search` for one on v1.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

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

// Where ouro-v2 sets no channel up itself; connect-telegram-on-v2.test.ts has the Mac.
const platform = Object.getOwnPropertyDescriptor(process, "platform")!
beforeEach(() => { Object.defineProperty(process, "platform", { ...platform, value: "linux" }) })

afterEach(() => {
  Object.defineProperty(process, "platform", platform)
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })})

const working = (sense: string, over: object = {}) => ({ sense, ok: true, code: "sense_ok", says: "last heard 2m ago", runs_on: null, ...over })
const broken = (sense: string, code: string, says: string) => ({ sense, ok: false, code, says, runs_on: null })
const lane = (name: string, over: object = {}) => ({ lane: name, provider: "minimax", model: "M3", answered_ms: 12, error: null, fallback: false, busy: false, ...over })

interface World {
  lanes?: object[]
  unset?: string[]
  providers?: object[]
  /** What else doctor says. */
  doctor?: object
  /** What `ouro-v2 models --test` answers in place of its lanes. */
  models?: string
  /** What doctor says about each sense that is on; the rest are off. */
  senses?: Array<{ sense: string }>
  sensesText?: string
  doctorText?: string
  keys?: string[]
}

/** Stands in for `ouro-v2 … --json`, answering as the real one does. */
function v2(world: World = {}) {
  return vi.fn(async (args: string[]) => {
    const say = (data: object | null, error: object | null = null) => ({ exitCode: error ? 1 : 0, stdout: JSON.stringify({ data, error }), stderr: "" })
    const text = (stderr: string) => ({ exitCode: 1, stdout: "", stderr })
    const on = world.senses ?? []
    switch (args[0]) {
      case "models":
        return world.models !== undefined ? text(world.models) : say({ lanes: world.lanes ?? [lane("outward"), lane("inner")], unset: world.unset ?? [], providers: world.providers ?? [] })
      case "senses":
        return world.sensesText !== undefined ? text(world.sensesText) : say({ senses: ["imessage", "teams", "cli"].map((id) => ({ id, enabled: id === "cli" })).concat(on.map(({ sense }) => ({ id: sense, enabled: true }))) })
      case "doctor":
        return world.doctorText !== undefined ? say(null, { message: world.doctorText }) : say({ senses: on, ...world.doctor })
      default:
        return say({ configured: (world.keys ?? []).includes(args[2]!) })
    }
  })
}

function connect(world: World = {}, over: Partial<OuroCliDeps> = {}) {
  const bundlesRoot = home({ slugger: "v2" })
  const captureV2Command = v2(world)
  const made = cli(bundlesRoot, { captureV2Command: captureV2Command as never, ...over })
  return { ...made, bundlesRoot, captureV2Command, connect: (...args: string[]) => made.run("connect", ...args, "--agent", "slugger") }
}

/** The menu's rows by label: each one's text up to the next row. */
function row(menu: string, label: string): string {
  const flat = menu.replace(/\s+/g, " ")
  const at = flat.search(new RegExp(`\\d\\. ${label.replace(/[()]/g, "\\$&")} `))
  if (at < 0) throw new Error(`no row ${label} in ${menu}`)
  return flat.slice(at).split(/ (?=\d\. [A-Z])/)[0]!
}

describe("ouro connect for an agent on ouro-v2", () => {
  it("lists each connection as ouro-v2 finds it, and asks nothing without a terminal", async () => {
    const promptInput = vi.fn(async () => "1")
    const { connect: run, deps, captureV2Command, bundlesRoot } = connect({
      senses: [working("bluebubbles"), broken("telegram", "sense_disconnected", "sense-telegram isn't connected"), working("mail", { runs_on: "mini" }), broken("voice", "sense_paused", "voice is paused."), broken("a2a", "daemon_not_running", "no daemon"), working("app-sessions")],
      keys: ["tavily", "github-copilot"],
    }, { promptInput })
    const menu = await run()

    expect(row(menu, "Providers")).toContain("outward: minimax / M3 answered just now; inner: minimax / M3 answered just now")
    expect(row(menu, "Web search")).toContain("Searches with its GitHub Copilot sign-in, then a Tavily key.")
    expect(row(menu, "iMessage")).toMatch(/ready last heard 2m ago\./)
    expect(row(menu, "Teams")).toMatch(/not attached Off\. Set up by hand: https:.*#33-/)
    expect(row(menu, "Mail")).toContain("Runs on mini, so leave it off here.")
    expect(row(menu, "Telegram")).toMatch(/needs attention sense-telegram isn't connected\. run: ouro repair --agent slugger/)
    expect(row(menu, "Voice")).toMatch(/voice is paused\. run: ouro doctor --agent slugger/)
    expect(row(menu, "Other agents (A2A)")).toMatch(/slugger isn't running here\. run: ouro up --agent slugger.*app-sessions.*ready/)
    // The stopped agent comes first, since nothing else works until it runs.
    expect(menu.replace(/\s+/g, " ")).toMatch(/Recommended next step Other agents \(A2A\)/)
    for (const word of ["providers", "search", "imessage", "teams", "mail", "telegram", "voice", "a2a"]) expect(menu).toContain(`Run: ouro connect ${word} --agent slugger`)
    expect(promptInput).not.toHaveBeenCalled()
    expect(deps.writeStdout).toHaveBeenCalledWith(menu)
    for (const [args] of captureV2Command.mock.calls) expect(args.slice(-2)).toEqual(["--bundle", path.join(bundlesRoot, "slugger.ouro")])
  })

  it.each<[World, RegExp]>([
    [{ lanes: [lane("outward", { answered_ms: null, error: "invalid request or response: HTTP 401" }), lane("inner")], providers: [{ provider: "minimax", error: "HTTP 401" }] }, /outward: minimax \/ M3 didn't answer: HTTP 401 run: ouro auth --agent slugger --provider minimax/],
    [{ lanes: [lane("outward"), lane("inner", { answered_ms: null, busy: true })], providers: [{ provider: "minimax", error: "429" }] }, /inner: .* no reason given run: ouro models --test --agent slugger --lane inner/],
    // The credential works: signing in again wouldn't change the model.
    [{ lanes: [lane("outward", { answered_ms: null, error: "no such model" })], providers: [{ provider: "minimax", error: null }] }, /no such model run: ouro models --test --agent slugger --lane outward/],
    // `ouro auth` can't sign in to a provider ouro-v2 doesn't have.
    [{ lanes: [lane("outward", { provider: "azure", answered_ms: null, error: "no such provider" })], providers: [{ provider: "azure", error: "x" }] }, /run: ouro models --test --agent slugger --lane outward/],
    [{ lanes: [lane("outward"), lane("inner"), lane("inner", { fallback: true, answered_ms: null, error: "x" })] }, /● ready outward/],
    [{ lanes: [lane("outward")], unset: ["inner"] }, /The inner lane has no model\. run: ouro use --agent slugger --lane inner/],
    [{ lanes: [lane("outward", { answered_ms: null, error: "e".repeat(200) })] }, /e{50,}\s?e*\.\.\./],
    [{ lanes: [] }, /Not tested: no lane has a model/],
    [{ models: "`models` does not accept --test" }, /too old to test a model\. run: ouro update/],
    [{ models: "" }, /ouro-v2 stopped with exit code 1 and said nothing/],
  ])("says how the models are doing: %o", async (world, expected) => {
    const menu = await connect(world).connect()
    expect(row(menu, "Providers")).toMatch(expected)
  })

  it.each<[World, RegExp]>([
    [{ sensesText: "boom" }, /Couldn't be checked: boom run: ouro doctor --agent slugger/],
    [{ doctorText: "no such bundle" }, /Couldn't be checked: no such bundle/],
  ])("says so when the channels can't be read: %o", async (world, expected) => {
    const here = connect(world)
    expect(row(await here.connect(), "Teams")).toMatch(expected)
    await expect(here.connect("teams")).rejects.toMatchObject({ code: "sense-not-working", message: expect.stringContaining("Teams couldn't be checked: ") })
  })

  it("recommends search last, then nothing", async () => {
    expect((await connect().connect()).replace(/\s+/g, " ")).toMatch(/Recommended next step Web search .*run: ouro connect search --agent slugger/)
    expect(await connect({ keys: ["brave-search"] }).connect()).toContain("Nothing slugger has turned on is known to be broken.")
  })

  it.each([
    ["1", /provider/i], ["2", /needs-terminal/],
    ["3", /#32-/], ["4", /#33-/], ["5", /#34-/], ["6", /#39-/], ["7", /#36-/], ["8", /#35-/],
    ["imessage", /#32-/], ["Teams", /#33-/], ["mail", /#34-/], ["telegram", /#39-/], ["voice", /#36-/], ["a2a", /#35-/], ["search", /needs-terminal/],
    ["", /^Nothing was changed\.$/], ["9", /no connection called "9"/], ["0", /no connection called "0"/], ["fax", /no connection called "fax", so nothing was changed/],
  ])("choosing %j at the menu goes where the row says", async (answer, expected) => {
    const asked: string[] = []
    const here = connect({}, { canAskPerson: () => true, promptSecret: undefined, promptInput: async (text) => { asked.push(text); return asked.length === 1 ? answer : "" } })
    const got = await here.connect().catch((error: Error & { code?: string }) => `${error.code} ${error.message}`)
    // The providers screen asks a question of its own.
    expect(answer === "1" ? asked[1] : got).toMatch(expected)
  })

  it("says a channel works, or why it doesn't and what to run", async () => {
    const here = connect({ senses: [working("imessage"), broken("a2a", "sense_disconnected", "sense-a2a isn't connected"), broken("voice", "sense_paused", "paused")] })
    expect(await here.connect("imessage")).toBe("iMessage is set up. last heard 2m ago.")
    await expect(here.connect("a2a")).rejects.toMatchObject({ code: "sense-not-working", message: expect.stringMatching(/isn't connected\. Nothing was changed\.\nRun: ouro repair --agent slugger\nIf slugger has it on another machine, leave it off here\..*#35-/) })
    await expect(here.connect("voice")).rejects.toMatchObject({ code: "sense-not-working", message: expect.stringMatching(/Run: ouro doctor --agent slugger$/) })
    await expect(here.connect("telegram")).rejects.toMatchObject({ code: "sense-not-set-up" })
    expect(here.deps.sendCommand).not.toHaveBeenCalled()
  })

  it.each(["sense_disconnected", "daemon_has_no_sense_socket"])("keeps what doctor says of an iMessage that isn't connected: %s", async (code) => {
    const { connect: run } = connect({ senses: [broken("imessage", code, "isn't connected")], doctor: { self_healing: { imessage_probe: { reachable: false } } } })
    expect(row(await run(), "iMessage")).toMatch(/needs attention isn't connected\. run: ouro repair --agent slugger/)
  })

  it.each<[string, object, RegExp, boolean]>([
    ["a refused webhook", { diagnostics: [{ severity: "info", code: "imessage_x", message: "fine" }, { severity: "warning", code: "imessage_webhook_rejected", message: "rejected 3 webhook(s)" }] }, /needs attention rejected 3 webhook\(s\)\. run: ouro doctor --agent slugger/, false],
    ["an error elsewhere", { diagnostics: [{ severity: "error", code: "lane_down", message: "no" }], self_healing: { imessage_probe: { reachable: true, unproven_for_ms: null } } }, /ready last heard 2m ago\./, true],
    ["no answer from its health check", { self_healing: { imessage_probe: { reachable: false } } }, /attached last heard 2m ago\. Not proven: its health check gave no answer/, true],
    ["no text since it started", { self_healing: { imessage_probe: { reachable: true, unproven_for_ms: 5 } } }, /attached last heard 2m ago\. Not proven yet: no text has come in/, true],
  ])("reads iMessage as doctor does: %s", async (_what, doctor, expected, works) => {
    const { connect: run } = connect({ senses: [working("imessage")], doctor })
    expect(row(await run(), "iMessage")).toMatch(expected)
    if (works) expect(await run("imessage")).toContain("iMessage is set up.")
    else await expect(run("imessage")).rejects.toMatchObject({ code: "sense-not-working" })
  })

  it("keeps a known iMessage failure when its pause could not be read", async () => {
    const { connect: run } = connect({
      senses: [working("imessage", { ok: null, code: null, unread: true, incoming: null, says: "connected; whether it is paused couldn't be read" })],
      doctor: { diagnostics: [{ severity: "warning", code: "imessage_webhook_rejected", message: "rejected 3 webhook(s)" }] },
    })
    expect(row(await run(), "iMessage")).toMatch(/needs attention rejected 3 webhook\(s\)\. run: ouro doctor --agent slugger/)
    await expect(run("imessage")).rejects.toMatchObject({ code: "sense-not-working" })
  })

  it("doesn't call a channel ready when doctor can't vouch for what comes in", async () => {
    const { connect: run } = connect({ senses: [working("teams", { incoming: "quiet", says: "connected; unusually quiet: 21 d since the last incoming message" })] })
    expect(row(await run(), "Teams")).toMatch(/attached connected; unusually quiet: 21 d/)
    const { connect: fresh } = connect({ senses: [working("teams", { incoming: "unproven" })] })
    expect(row(await fresh(), "Teams")).toMatch(/attached last heard 2m ago/)
    const { connect: usual } = connect({ senses: [working("teams", { incoming: "usual" })] })
    expect(row(await usual(), "Teams")).toMatch(/ready last heard 2m ago/)
    const { connect: pause } = connect({ senses: [working("teams", { ok: null, code: null, incoming: null, unread: true, says: "connected; whether it is paused couldn't be read" })] })
    expect(row(await pause(), "Teams")).toMatch(/attached connected; whether it is paused couldn't be read/)
  })

  it("says when a channel is on and doctor doesn't mention it", async () => {
    const answer = v2()
    const here = connect({}, { captureV2Command: (async (args: string[]) =>
      args[0] === "senses" ? { exitCode: 0, stdout: JSON.stringify({ data: { senses: [{ id: "teams", enabled: true }] } }), stderr: "" } : answer(args)) as never })
    await expect(here.connect("teams")).rejects.toThrow("On, and doctor says nothing about it.")
  })

  it("links to sections the guide has", async () => {
    const guide = fs.readFileSync(path.join(__dirname, "../../../../docs/migrations/v1-to-v2-cutover.md"), "utf-8")
    const anchors = guide.split("\n").filter((line) => line.startsWith("#")).map((line) => line.replace(/^#+ /, "").toLowerCase().replace(/[^\w\- ]/g, "").replace(/ /g, "-"))
    const linked = [...(await connect().connect()).matchAll(/v1-to-v2-cutover\.md#(\S+)/g)].map(([, anchor]) => anchor)
    expect(linked).toHaveLength(6)
    expect(linked.filter((anchor) => !anchors.includes(anchor!))).toEqual([])
  })

  it.each([
    [["perplexity"], "runs-on-v2", "ouro connect search --agent slugger"],
    [["embeddings"], "runs-on-v2", "ouro memory search"],
    [["workbench"], "runs-on-v2", "ouro connect --agent slugger"],
    [["mail", "--rotate-missing-mail-keys"], "v1-only-flag", "Without it, run: ouro connect mail --agent slugger"],
    [["a2a", "--host", "0.0.0.0"], "v1-only-flag", "--host is for setting this up"],
    [["a2a", "--port", "1234"], "v1-only-flag", "--port is for setting this up"],
    [["a2a", "--public-url", "https://a.example.test"], "v1-only-flag", "--public-url is for setting this up"],
  ])("refuses what only v1 has: %j", async (args, code, says) => {
    await expect(connect().connect(...args)).rejects.toMatchObject({ code, message: expect.stringContaining(says) })
  })

  it("says what to do when ouro-v2 is missing", async () => {
    await expect(connect({}, { captureV2Command: vi.fn(async () => null) }).connect()).rejects.toMatchObject({ code: "v2-missing" })
  })
})

describe("ouro connect search", () => {
  const answers = (status: number) => vi.fn(async (_url: string, _init: RequestInit) => new Response("{}", { status }))
  function keyFile(key: string): string {
    const file = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-search-key-")), "key")
    roots.push(path.dirname(file))
    fs.writeFileSync(file, `${key}\n`)
    return file
  }

  it.each(["BSA one\nBSA two", "BSA\u2013dash", "tvly-a b"])("refuses %j as a key, unsent and unsaved", async (key) => {
    const fetchImpl = answers(200)
    const here = connect({}, { fetchImpl: fetchImpl as never, canAskPerson: () => true, promptSecret: vi.fn(async () => key) })
    await expect(here.connect("search")).rejects.toMatchObject({ code: "search-key-refused" })
    expect(fetchImpl).not.toHaveBeenCalled()
    expect(here.deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([
    ["tvly-abc", "tavily", "https://api.tavily.com/search"],
    ["BSAabc", "brave-search", "https://api.search.brave.com/res/v1/web/search?q=ouroboros&count=1"],
  ])("tests %s, then has ouro-v2 keep it", async (key, provider, url) => {
    const fetchImpl = answers(200)
    const here = connect({ keys: [provider] }, { fetchImpl: fetchImpl as never })
    const said = await here.connect("search", "--api-key-file", keyFile(key))
    expect(fetchImpl.mock.calls.map(([sent]) => sent)).toEqual([url])
    expect(JSON.stringify(fetchImpl.mock.calls[0]![1])).toContain(key)
    expect(here.deps.runV2Command).toHaveBeenCalledWith("auth", ["auth", "--provider", provider, "--credential-stdin", "--bundle", path.join(here.bundlesRoot, "slugger.ouro")], { input: key })
    expect(said).toMatch(/answered a test search with this key\. slugger uses it from its next search, on this machine only\.$/)
    expect(said).not.toContain(key)
  })

  it("takes a key typed unseen, and says the order when there are several", async () => {
    const promptSecret = vi.fn(async () => " tvly-abc ")
    const here = connect({ keys: ["tavily", "brave-search"] }, { fetchImpl: answers(200) as never, canAskPerson: () => true, promptSecret })
    expect(await here.connect("search")).toContain("It searches with a Brave Search key, then a Tavily key, each when the one before fails.")
    promptSecret.mockResolvedValueOnce("  ")
    await expect(here.connect("search")).rejects.toThrow("No key was typed, so nothing was changed.")
  })

  it.each([["tvly-abc", 401], ["BSAabc", 403], ["BSAabc", 422]])("saves nothing when the service turns %s down with %i", async (key, status) => {
    const here = connect({}, { fetchImpl: answers(status) as never })
    await expect(here.connect("search", "--api-key-file", keyFile(key))).rejects.toMatchObject({ code: "search-key-refused", message: expect.stringContaining(`HTTP ${status}`) })
    expect(here.deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each(["pplx-abc", "sk-abc", "ghp_abc", "github_pat_abc"])("never sends %s to a search service", async (key) => {
    const fetchImpl = answers(200)
    const here = connect({}, { fetchImpl: fetchImpl as never })
    await expect(here.connect("search", "--api-key-file", keyFile(key))).rejects.toMatchObject({ code: "search-key-refused" })
    expect(fetchImpl).not.toHaveBeenCalled()
    expect(here.deps.runV2Command).not.toHaveBeenCalled()
  })

  it("saves the key untested when the service can't say", async () => {
    const file = keyFile("tvly-abc")
    expect(await connect({}, { fetchImpl: answers(422) as never }).connect("search", "--api-key-file", file)).toContain("Tavily answered HTTP 422, which doesn't say")
    expect(await connect({}, { fetchImpl: vi.fn(async () => { throw new Error("offline") }) as never }).connect("search", "--api-key-file", file)).toContain("Tavily couldn't be reached, so the key is saved without a test.")
  })

  it("passes on ouro-v2's failure to save", async () => {
    const here = connect({}, { fetchImpl: answers(200) as never, runV2Command: vi.fn(async () => 4) })
    expect(await here.connect("search", "--api-key-file", keyFile("tvly-abc"))).toContain("The key wasn't saved; the reason is above.")
    expect(here.deps.setExitCode).toHaveBeenCalledWith(4)
  })

  it("reads --api-key-file only where a key goes, and only on ouro-v2", async () => {
    await expect(connect().connect("a2a", "--api-key-file", "/dev/stdin")).rejects.toThrow("--api-key-file requires `ouro connect search`, ")
    const { run } = cli(home({ ada: "v1" }), { promptSecret: async () => "" })
    await expect(run("connect", "search", "--agent", "ada", "--api-key-file", "/dev/stdin")).rejects.toMatchObject({ code: "usage", message: expect.stringContaining("run: ouro connect search --agent ada") })
    // On v1 the agent searches with Perplexity, so that is what `search` sets up.
    await expect(run("connect", "search", "--agent", "ada")).rejects.toThrow("Perplexity")
    await expect(run("connect", "search", "--agent", "ada", "--api-key-file")).rejects.toThrow()
  })
})
