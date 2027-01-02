// `ouro connect voice` for an agent on ouro-v2 on a Mac, where ouro-v2 sets the phone line up itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { PassThrough } from "stream"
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
import { createDefaultOuroCliDeps, parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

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
function job(name: string, agent = "ada", program = "sense-voice", more = `<string>--keychain-account</string><string>${SID}</string>`): void {
  const jobs = path.join(dir, "Library", "LaunchAgents")
  fs.mkdirSync(jobs, { recursive: true })
  fs.writeFileSync(path.join(jobs, name), `<string>/bin/${program}</string><string>/x/${agent}.ouro/state/sense.sock</string>${more}`)
}

beforeEach(() => {
  on("darwin")
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-voice-v2-"))
  root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(root, { recursive: true })
  agentJson()
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  store.vault = store.missing
  store.here = store.missing
})

afterEach(() => {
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
    promptInput: vi.fn(async (question: string) => question.startsWith("Twilio Account SID") ? ` ${SID} ` : ` ${URL_} `),
    promptSecret: vi.fn(async (question: string) => question.startsWith("Twilio") ? ` ${TOKEN} ` : ` ${KEY} `),
    setExitCode: vi.fn(),
    captureV2Command,
    runV2Command,
    ...over,
  } as unknown as OuroCliDeps
  const connect = async (...args: string[]) => {
    const gated = gateCommandArgs(["connect", ...args, "--agent", path.basename(root, ".ouro")], false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  const handed = () => runV2Command.mock.calls.map(([, args, options]) => {
    expect(args.slice(0, 3)).toEqual(["senses", "--connect", "voice"])
    expect(args.slice(-2)).toEqual(["--bundle", root])
    return [args.slice(3, -2).join(" "), JSON.parse(options!.input!)]
  })
  return { deps, connect, handed }
}

const SID = `AC${"1".repeat(32)}`
const TOKEN = "a".repeat(32)
const KEY = "sk-typed"
const URL_ = "https://mac.example"
const alone = { canAskPerson: () => false }
const cutOff = { ok: false, code: "sense_disconnected", says: "sense-voice isn't connected" }
const works = { ok: true, code: "sense_ok", says: "answers calls" }
const line = `--account-sid ${SID} --public-url ${URL_}`
const typed = { twilioToken: TOKEN, openaiKey: KEY, v1: {}, was: [] }
const said = (deps: OuroCliDeps) => vi.mocked(deps.writeStdout).mock.calls.flat().join("\n")
const asked = (deps: OuroCliDeps) => vi.mocked(deps.promptSecret!).mock.calls.flat().join("\n")
const found = (config: Record<string, unknown>) => ({ ok: true, itemPath: "x", revision: "1", updatedAt: "", config })
const OLD = `AC${"2".repeat(32)}`

function onV1(shared: Record<string, unknown>, here?: Record<string, unknown>): void {
  agentJson({ senses: { voice: { enabled: true } }, vault: {} })
  store.vault = found(shared)
  store.here = here ? found({ voice: here }) : store.missing
}

function setUp(): void {
  agentJson({ senses: { voice: { enabled: true, listen: "127.0.0.1:18777" } } })
  job("bot.ouro.v2.ada.voice.plist")
}

function file(text: string): string {
  const at = path.join(dir, "secrets")
  fs.writeFileSync(at, text)
  return at
}

describe("ouro connect voice on ouro-v2", () => {
  it.each([
    { flags: [], names: [], hint: "Run `ouro` to hatch one or `ouro clone <remote>` to add an existing agent." },
    { flags: ["--number", "+15550100"], names: ["ada"], hint: "Agents here: ada." },
  ])("names a missing agent instead of treating it as v1 with $flags", async ({ flags, names, hint }) => {
    if (names.length === 0) fs.rmSync(path.join(dir, "AgentBundles"), { recursive: true })
    const here = mac()
    await expect(runOuroCli(["connect", "voice", "--agent", "Nobody", ...flags], here.deps)).rejects.toMatchObject({
      code: "no-agent", message: `There is no agent named Nobody here. ${hint}`,
    })
    expect(said(here.deps)).toBe("")
    expect(here.handed()).toEqual([])
  })

  it.for(["Twilio Account SID", "The tunnel's https address", "Twilio auth token", "OpenAI API key"])("stops at Ctrl+C during %s", async (stop, { onTestFinished }) => {
    const input = Object.assign(new PassThrough(), { isTTY: true })
    const output = Object.assign(new PassThrough(), { isTTY: true })
    const stdin = Object.getOwnPropertyDescriptor(process, "stdin")!
    const stdout = Object.getOwnPropertyDescriptor(process, "stdout")!
    const { promptInput, promptSecret } = createDefaultOuroCliDeps()
    const here = mac([], undefined, { promptInput, promptSecret })
    let shown = ""
    output.on("data", (chunk) => {
      const text = chunk.toString()
      shown += text
      const answer = text.includes(stop) ? "\x03" : text.includes("Twilio Account SID") ? `${SID}\r`
        : text.includes("The tunnel's https address") ? `${URL_}\r` : text.includes("Twilio auth token") ? `${TOKEN}\r` : undefined
      if (answer) setImmediate(() => input.write(answer))
    })
    onTestFinished(() => {
      Object.defineProperty(process, "stdin", stdin)
      Object.defineProperty(process, "stdout", stdout)
    })
    Object.defineProperty(process, "stdin", { configurable: true, value: input })
    Object.defineProperty(process, "stdout", { configurable: true, value: output })
    await expect(here.connect("voice")).rejects.toThrow("Aborted with Ctrl+C")
    expect(shown).toContain(stop)
    expect(shown).not.toContain(TOKEN)
    expect(here.handed()).toEqual([])
  })

  it("says what it costs and what the tunnel leads to, then asks and leaves the rest to ouro-v2", async () => {
    const here = mac()
    expect(await here.connect("voice")).toBe("")
    expect(here.handed()).toEqual([[`--listen 127.0.0.1:18910 ${line}`, typed]])
    expect(said(here.deps)).toMatch(/Both charge for calls\. .*leads to port 18910 of this Mac/)
    expect(vi.mocked(here.deps.writeStdout).mock.invocationCallOrder[0]).toBeLessThan(vi.mocked(here.deps.promptInput!).mock.invocationCallOrder[0]!)
    expect(asked(here.deps)).not.toContain("Return")
  })

  it("takes the whole line from a program, the secrets in either order", async () => {
    const given = ["--account-sid", SID, "--public-url", URL_]
    for (const text of [`${TOKEN}\n${KEY}\n`, `${KEY}\r\n${TOKEN}`]) {
      const filed = mac([], undefined, alone)
      await filed.connect("voice", ...given, "--api-key-file", file(text), "--port", "19000", "--number", "+15550100", "--voice", "marin")
      expect(filed.handed()).toEqual([[`--listen 127.0.0.1:19000 ${line} --number +15550100 --voice marin`, typed]])
    }
    for (const some of [[], given, given.slice(0, 2).concat("--api-key-file", file(TOKEN)), given.slice(2).concat("--api-key-file", file(TOKEN))]) {
      const short = mac([], undefined, alone)
      await expect(short.connect("voice", ...some)).rejects.toMatchObject({
        code: "needs-terminal", message: expect.stringMatching(/run: ouro connect voice --agent ada --account-sid <AC…> --public-url <https address> --api-key-file <path, or \/dev\/stdin>$/),
      })
      expect(short.handed()).toEqual([])
    }
    agentJson({ vault: {} })
    store.vault = { ok: false, reason: "unavailable", itemPath: "x", error: "it is locked." }
    await expect(mac([], undefined, alone).connect("voice")).rejects.toThrow("can't be read: it is locked. To use those: ouro vault unlock --agent ada")
  })

  it("sends nothing when a secret is neither of the two", async () => {
    for (const text of [`SK${"1".repeat(32)}`, `${TOKEN} ${"b".repeat(32)}`, `sk-one sk-two`]) {
      const wrong = mac([], undefined, alone)
      await expect(wrong.connect("voice", "--api-key-file", file(text), "--account-sid", SID, "--public-url", URL_)).rejects.toMatchObject({ code: "phone-secret-unclear", message: expect.stringContaining("to use Azure, follow https://") })
      expect(wrong.handed()).toEqual([])
    }
  })

  it("changes only what is given once it is set up", async () => {
    setUp()
    // The keys it has go on, so a person isn't asked for them.
    const moved = mac(["voice"], works)
    await moved.connect("voice", "--public-url", "https://b.example")
    await moved.connect("voice", "--voice", "ash", "--account-sid", SID)
    expect(moved.handed()).toEqual([["--listen 127.0.0.1:18777 --public-url https://b.example", { was: [] }], [`--listen 127.0.0.1:18777 --account-sid ${SID} --voice ash`, { was: [] }]])
    expect(moved.deps.promptSecret).not.toHaveBeenCalled()

    // Another account has another token.
    const other = mac(["voice"], works)
    await other.connect("voice", "--account-sid", OLD)
    expect(other.handed()).toEqual([[`--listen 127.0.0.1:18777 --account-sid ${OLD}`, { ...typed, v1: undefined }]])

    const oneKey = mac(["voice"], works, alone)
    await oneKey.connect("voice", "--api-key-file", file("sk-new"))
    expect(oneKey.handed()).toEqual([["--listen 127.0.0.1:18777", { openaiKey: "sk-new", was: [] }]])

    const broken = mac(["voice"], cutOff, { promptSecret: vi.fn(async (_question: string) => "") })
    await broken.connect("voice")
    expect(broken.handed()).toEqual([["--listen 127.0.0.1:18777", { was: [] }]])
    expect(asked(broken.deps).match(/Return to keep the one it has\./g)).toHaveLength(2)
    expect(said(broken.deps)).not.toContain("charge")
  })

  it("goes on with the line it had on v1", async () => {
    const shared = { voice: { twilioAccountSid: SID, twilioAuthToken: TOKEN, openaiRealtimeApiKey: "sk-v1", openaiRealtimeVoice: "sage" } }
    onV1(shared, { twilioPublicUrl: `${URL_}/`, twilioPort: 4002, twilioBasePath: "/calls/" })
    const kept = mac(["voice"], cutOff, alone)
    await kept.connect("voice")
    const was = [`${URL_}/calls/incoming`, `${URL_}/voice/twilio/incoming`]
    expect(kept.handed()).toEqual([[`--listen 127.0.0.1:4002 ${line} --voice sage`, { v1: { twilioToken: TOKEN, openaiKey: "sk-v1" }, was }]])
    expect(said(kept.deps)).toContain("For new ones, add --api-key-file")

    // Either secret can be typed over; Return keeps it.
    const half = mac(["voice"], cutOff, { promptSecret: vi.fn(async (question: string) => question.startsWith("Twilio") ? "" : "sk-new") })
    await half.connect("voice")
    expect(half.handed()[0]![1]).toEqual({ openaiKey: "sk-new", v1: { twilioToken: TOKEN, openaiKey: "sk-v1" }, was })
    expect(half.deps.promptInput).not.toHaveBeenCalled()
    expect(asked(half.deps).match(/the one it had on v1\./g)).toHaveLength(2)

    // Its token is no good to another account.
    await expect(mac(["voice"], cutOff, alone).connect("voice", "--account-sid", OLD)).rejects.toMatchObject({ code: "needs-terminal" })

    // Once it is here, only where its number rang on v1 still matters.
    agentJson({ senses: { voice: { enabled: true, listen: "127.0.0.1:4002" } }, vault: {} })
    job("bot.ouro.v2.ada.voice.plist")
    const again = mac(["voice"], cutOff, alone)
    await again.connect("voice", "--api-key-file", file("sk-new"))
    expect(again.handed()).toEqual([["--listen 127.0.0.1:4002", { openaiKey: "sk-new", was }]])
  })

  it("finds v1's OpenAI key and voice wherever v1 kept them", async () => {
    const voice = { twilioAccountSid: SID, twilioAuthToken: TOKEN }
    onV1({ voice, integrations: { openaiApiKey: "sk-shared", openaiEmbeddingsApiKey: "sk-search" } }, { twilioPublicUrl: URL_, openaiRealtimeVoice: "someone else's" })
    const one = mac(["voice"], cutOff, alone)
    await one.connect("voice")
    expect(one.handed()).toEqual([[`--listen 127.0.0.1:18910 ${line}`, { v1: { twilioToken: TOKEN, openaiKey: "sk-shared" }, was: [`${URL_}/voice/agents/ada/twilio/incoming`, `${URL_}/voice/twilio/incoming`] }]])
    onV1({ voice, integrations: { openaiEmbeddingsApiKey: "sk-search" } }, { twilioPublicUrl: URL_ })
    const two = mac(["voice"], cutOff, alone)
    await two.connect("voice")
    expect(two.handed()[0]![1]).toMatchObject({ v1: { openaiKey: "sk-search" } })

    // v1 wrote a name in an address in small letters, without spaces.
    fs.renameSync(root, root = path.join(dir, "AgentBundles", "Ada Two.ouro"))
    const three = mac(["voice"], cutOff, alone)
    await three.connect("voice")
    expect(three.handed()[0]![1]).toMatchObject({ was: [`${URL_}/voice/agents/ada-two/twilio/incoming`, `${URL_}/voice/twilio/incoming`] })

    onV1({})
    const none = mac(["voice"], cutOff)
    await none.connect("voice")
    expect(none.handed()).toEqual([[`--listen 127.0.0.1:18910 ${line}`, typed]])
    store.vault = store.missing
    const empty = mac(["voice"], cutOff)
    await empty.connect("voice")
    expect(empty.handed()).toEqual([[`--listen 127.0.0.1:18910 ${line}`, typed]])
  })

  it("stops when the vault that has its v1 keys and port can't be read", async () => {
    agentJson({ senses: { voice: { enabled: true } }, vault: {} })
    store.vault = { ok: false, reason: "unavailable", itemPath: "x", error: "it is locked." }
    const locked = mac(["voice"], cutOff)
    await expect(locked.connect("voice")).rejects.toMatchObject({
      code: "v1-vault-unread", message: expect.stringMatching(/it is locked\. Nothing was changed\. Run: ouro vault unlock --agent ada\n.*--port 18910/),
    })
    expect(locked.handed()).toEqual([])
    const anew = mac(["voice"], cutOff)
    await anew.connect("voice", "--port", "18910")
    expect(anew.handed()).toEqual([[`--listen 127.0.0.1:18910 ${line}`, typed]])
  })

  it("checks a line that works all the way to its number, and asks for nothing", async () => {
    setUp()
    const here = mac(["voice"], works)
    expect(await here.connect("voice")).toBe("")
    expect(here.handed()).toEqual([["--listen 127.0.0.1:18777", { was: [] }]])
    expect(said(here.deps)).toContain("To give it a new Twilio auth token or OpenAI key, run: ouro connect voice --agent ada --api-key-file <path, or /dev/stdin>")
    expect(here.deps.promptSecret).not.toHaveBeenCalled()

    agentJson({ senses: { voice: { enabled: true } } })
    const unnamed = mac(["voice"], works, alone)
    await unnamed.connect("voice")
    expect(unnamed.handed()).toEqual([["--listen 127.0.0.1:18910", { was: [] }]])

    // One set up by hand has its keys where only it looks, and one on another machine is that machine's.
    job("bot.ouro.v2.ada.voice.plist", "ada", "sense-voice", "")
    for (const row of [works, { ...works, runs_on: "mini" }]) {
      const elsewhere = mac(["voice"], row)
      expect(await elsewhere.connect("voice")).toContain("Voice is set up")
      expect(elsewhere.handed()).toEqual([])
    }
  })

  it("offers it in the menu", async () => {
    const menu = async (...given: Parameters<typeof mac>) => (await mac(...given).connect()).replace(/\s+/g, " ")
    expect(await menu([], undefined, alone)).toMatch(/Voice ◌ not attached Off\. It lets people phone the agent.*run: ouro connect voice --agent ada/)
    agentJson({ senses: { voice: { enabled: true } } })
    expect(await menu(["voice"], cutOff, alone)).toMatch(/Voice .{0,20}needs attention On, from v1 or another Mac, and not set up here yet\. run: ouro connect voice --agent ada/)
  })

  it("never takes a key typed for OpenAI for a Twilio token", async () => {
    setUp()
    const here = mac(["voice"], cutOff, { promptSecret: vi.fn(async (question: string) => question.startsWith("Twilio") ? "" : "b".repeat(32)) })
    await expect(here.connect("voice")).rejects.toMatchObject({ code: "phone-secret-unclear" })
    expect(here.handed()).toEqual([])
  })

  it("gives a line a speech model with the keys it has", async () => {
    setUp()
    const here = mac(["voice"], works)
    await here.connect("voice", "--speech-model", "gpt-4o-mini-tts", "--realtime-model", "gpt-realtime-2.1")
    expect(here.handed()).toEqual([["--listen 127.0.0.1:18777 --speech-model gpt-4o-mini-tts --realtime-model gpt-realtime-2.1", { was: [] }]])
    expect(asked(here.deps)).toBe("")
  })

  it("refuses its flags where they do nothing", async () => {
    const flags = [["--account-sid", SID], ["--number", "+1"], ["--voice", "ash"], ["--speech-model", "tts-1"], ["--realtime-model", "r"], ["--port", "1"], ["--public-url", URL_]] as const
    for (const [flag, value] of flags.slice(0, 5)) {
      expect(() => parseOuroCommand(["connect", "a2a", flag, value])).toThrow("--account-sid, --number, --voice, --speech-model and --realtime-model require `ouro connect voice`.")
    }
    on("linux")
    for (const [flag, value] of flags) {
      await expect(mac().connect("voice", flag, value)).rejects.toMatchObject({ code: "v1-only-flag", message: expect.stringContaining(flag) })
    }
    fs.writeFileSync(path.join(root, "bundle-meta.json"), "{}")
    for (const [flag, value] of flags) {
      await expect(mac().connect("voice", flag, value)).rejects.toMatchObject({ code: "usage", message: expect.stringContaining(`${flag} works only for agents that run on ouro-v2`) })
    }
  })
})
