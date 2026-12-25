// `ouro connect mail` and `ouro account ensure` for an agent on ouro-v2 on a Mac, where ouro-v2 sets the mailbox up itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const store = vi.hoisted(() => {
  const missing = { ok: false, reason: "missing", itemPath: "x", error: "missing" } as Record<string, unknown>
  return { missing, vault: missing }
})
vi.mock("../../../heart/runtime-credentials", async (original) => ({
  ...await original<Record<string, unknown>>(),
  refreshRuntimeCredentialConfig: vi.fn(async () => store.vault),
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

/** This Mac's own launchd job for the agent's mail. */
function job(): void {
  const jobs = path.join(dir, "Library", "LaunchAgents")
  fs.mkdirSync(jobs, { recursive: true })
  fs.writeFileSync(path.join(jobs, "bot.ouro.v2.ada.mail.plist"), "<string>/bin/sense-mail</string><string>/x/ada.ouro/state/sense.sock</string>")
}

function list(more: Record<string, unknown>): void {
  const file = path.join(root, "state", "senses", "mail", "may-write.json")
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, JSON.stringify({ enabled: true, killSwitch: false, allowedRecipients: [], allowedDomains: [], ...more }))
}

beforeEach(() => {
  on("darwin")
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-mail-v2-"))
  root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(root, { recursive: true })
  agentJson()
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  store.vault = store.missing
})

afterEach(() => {
  Object.defineProperty(process, "platform", platform)
  fs.rmSync(dir, { recursive: true, force: true })
})

/** A Mac where mail is on when `sense` is given, and doctor says that of it. */
function mac(sense?: { ok: boolean; code: string; says: string }, over: Partial<OuroCliDeps> = {}) {
  const captureV2Command = vi.fn(async ([name]: string[]) => {
    const data = name === "senses" ? { senses: sense ? [{ id: "mail", enabled: true }] : [] }
      : name === "doctor" ? { senses: sense ? [{ sense: "mail", runs_on: null, ...sense }] : [] }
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
    promptInput: vi.fn(async () => " sam@example.com  example.org "),
    promptSecret: vi.fn(async () => " typed "),
    setExitCode: vi.fn(),
    captureV2Command,
    runV2Command,
    ...over,
  } as unknown as OuroCliDeps
  const run = async (...args: string[]) => {
    const gated = gateCommandArgs([...args, "--agent", "ada"], false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  const handed = () => runV2Command.mock.calls.map(([, args, options]) => {
    expect(args.slice(0, 3)).toEqual(["senses", "--connect", "mail"])
    expect(args.slice(-2)).toEqual(["--bundle", root])
    return [args.slice(3, -2).join("|"), options!.input]
  })
  return { deps, run, connect: (...args: string[]) => run("connect", ...args), handed }
}

const alone = { canAskPerson: () => false }
const cutOff = { ok: false, code: "sense_disconnected", says: "sense-mail isn't connected" }
const works = { ok: true, code: "sense_ok", says: "last heard 2m ago" }
const V1 = "https://mail.v1.example"
const KEYS = { key_1: "-----BEGIN PRIVATE KEY-----" }
const POLICY = { allowedRecipients: ["ari@example.com"] }

function onV1(workSubstrate: Record<string, unknown> | undefined, mailroom?: Record<string, unknown>): void {
  agentJson({ senses: { mail: { enabled: true } }, vault: {} })
  store.vault = { ok: true, itemPath: "x", revision: "1", updatedAt: "", config: { workSubstrate, mailroom } }
}

describe("ouro connect mail on ouro-v2", () => {
  it("asks for the token unseen and who the agent may write to", async () => {
    const typed = mac()
    expect(await typed.connect("mail")).toBe("")
    expect(typed.handed()).toEqual([[`--may-write|sam@example.com  example.org`, "typed"]])
    expect(vi.mocked(typed.deps.promptSecret!).mock.calls[0]![0]).toMatch(/\(https:\/\/mail\.ouro\.bot\), from whoever runs it\. $/)

    const nobody = mac(undefined, { promptInput: vi.fn(async () => "") })
    await nobody.run("account", "ensure")
    expect(nobody.handed()).toEqual([["", "typed"]])
  })

  it("takes everything from a program, and says what is missing", async () => {
    const file = path.join(dir, "token")
    fs.writeFileSync(file, "filed\n")
    const filed = mac(undefined, alone)
    await filed.connect("mail", "--api-key-file", file, "--may-write", "a@example.com", "--may-write", "example.org", "--port", "19000", "--server-url", "https://b.example", "--rotate-missing-mail-keys")
    expect(filed.handed()).toEqual([["--listen|127.0.0.1:19000|--server-url|https://b.example|--may-write|a@example.com example.org|--rotate-missing-mail-keys", "filed"]])

    // ouro-v2 has the token when an earlier try saved it, and says how to give it when not.
    const again = mac(undefined, alone)
    await again.connect("mail", "--rotate-missing-mail-keys")
    expect(again.handed()).toEqual([[`--rotate-missing-mail-keys`, ""]])
    expect(again.deps.writeStdout).not.toHaveBeenCalled()
    agentJson({ vault: {} })
    store.vault = { ok: false, reason: "unavailable", itemPath: "x", error: "it is locked." }
    const locked = mac(undefined, alone)
    await locked.connect("mail")
    expect(locked.deps.writeStdout).toHaveBeenCalledWith(expect.stringContaining("can't be read: it is locked. To use that one: ouro vault unlock --agent ada"))
  })

  it("asks who it may write to only while no list says", async () => {
    list({ allowedDomains: ["example.org"] })
    const listed = mac()
    await listed.connect("mail", "--rotate-missing-mail-keys")
    expect(listed.deps.promptInput).not.toHaveBeenCalled()
    expect(listed.handed()).toEqual([[`--rotate-missing-mail-keys`, "typed"]])
    expect(vi.mocked(listed.deps.promptSecret!).mock.calls[0]![0]).toContain("Press Return to keep the one it has.")
  })

  it("goes on with the mail it had on v1, and gives its token to no other service", async () => {
    onV1({ mode: "hosted", mailControl: { url: V1, token: "from v1" } }, { privateKeys: KEYS, autonomousSendPolicy: POLICY })
    const kept = mac(cutOff)
    await kept.connect("mail")
    expect(kept.deps.promptSecret).not.toHaveBeenCalled()
    expect(kept.deps.promptInput).not.toHaveBeenCalled()
    const [[args, input]] = kept.handed()
    expect(args).toBe(`--server-url|${V1}`)
    expect(JSON.parse(input!)).toEqual({ token: "", v1Token: "from v1", privateKeys: KEYS, autonomousSendPolicy: POLICY })

    const same = mac(cutOff, alone)
    await same.connect("mail", "--server-url", "https://MAIL.v1.example/")
    expect(JSON.parse(same.handed()[0]![1]!).v1Token).toBe("from v1")
    const other = mac(cutOff, alone)
    await other.connect("mail", "--server-url", "https://b.example")
    expect(other.handed()).toEqual([[`--server-url|https://b.example`, ""]])

    onV1({ mode: "hosted", mailControl: { url: V1, adminToken: "older name" } })
    const older = mac(cutOff, alone)
    await older.connect("mail")
    expect(older.handed()).toEqual([[`--server-url|${V1}`, JSON.stringify({ token: "", v1Token: "older name" })]])
  })

  it("starts anew when v1 had no hosted mail", async () => {
    for (const substrate of [undefined, { mode: "local", mailControl: { url: V1, token: "from v1" } }]) {
      onV1(substrate, { privateKeys: KEYS })
      const anew = mac(cutOff)
      await anew.connect("mail")
      expect(anew.handed()[0]![1]).toBe("typed")
    }
    // A token whose service isn't known goes nowhere.
    onV1({ mode: "hosted", mailControl: { token: "from v1" } })
    const lost = mac(cutOff)
    await lost.connect("mail")
    expect(lost.handed()[0]![1]).toBe("typed")
    onV1({ mode: "hosted" }, {})
    const bare = mac(cutOff)
    await bare.connect("mail")
    expect(bare.handed()[0]![1]).toBe("typed")
    agentJson({ vault: {} })
    store.vault = store.missing
    const empty = mac()
    await empty.connect("mail")
    expect(empty.handed()[0]![1]).toBe("typed")
  })

  it("stops when the vault that has its v1 key can't be read", async () => {
    agentJson({ senses: { mail: { enabled: true } }, vault: {} })
    store.vault = { ok: false, reason: "unavailable", itemPath: "x", error: "it is locked." }
    const locked = mac(cutOff)
    await expect(locked.connect("mail")).rejects.toMatchObject({
      code: "v1-vault-unread", message: expect.stringMatching(/it is locked\. Nothing was changed\. Run: ouro vault unlock --agent ada\n.*--rotate-missing-mail-keys/),
    })
    expect(locked.handed()).toEqual([])
    const anew = mac(cutOff)
    await anew.run("account", "ensure", "--rotate-missing-mail-keys")
    expect(anew.handed()).toEqual([[`--may-write|sam@example.com  example.org|--rotate-missing-mail-keys`, "typed"]])
  })

  it("changes only what is given once it is set up", async () => {
    agentJson({ senses: { mail: { enabled: true, health_listen: "127.0.0.1:18777" } } })
    job()
    const may = mac(works)
    await may.connect("mail", "--may-write", "nobody")
    expect(may.handed()).toEqual([["--may-write|nobody", ""]])
    const port = mac(works)
    await port.connect("mail", "--port", "18778")
    expect(port.handed()).toEqual([["--listen|127.0.0.1:18778", ""]])
    expect(may.deps.promptSecret).not.toHaveBeenCalled()
    expect(port.deps.promptSecret).not.toHaveBeenCalled()

    // Another service needs a token of its own.
    const moved = mac(works)
    await moved.connect("mail", "--server-url", "https://b.example")
    expect(moved.handed()).toEqual([["--server-url|https://b.example", "typed"]])
    expect(vi.mocked(moved.deps.promptSecret!).mock.calls[0]![0]).not.toContain("Return")

    // Return leaves ouro-v2 the token it has.
    const broken = mac(cutOff, { promptSecret: vi.fn(async () => "") })
    await broken.connect("mail")
    expect(broken.handed()).toEqual([["", ""]])
    expect(vi.mocked(broken.deps.promptSecret!).mock.calls[0]![0]).toContain("Press Return to keep the one it has.")
    expect(broken.deps.promptInput).not.toHaveBeenCalled()
  })

  it("says who it writes to when it works", async () => {
    const change = "To change who it may write to, run: ouro connect mail --agent ada --may-write <address or domain>, once for each, or `nobody`. That replaces the list. When the mail service's token changes, run it with --api-key-file <path>"
    expect(await mac(works).connect("mail")).toBe(`Mail is set up. last heard 2m ago. ${change}`)
    list({ mailboxAddress: "ada@ouro.bot", allowedRecipients: ["sam@example.com"], allowedDomains: ["example.org"] })
    const here = mac(works)
    expect(await here.connect("mail")).toContain("Its address is ada@ouro.bot. It writes only to sam@example.com, anyone at example.org.")
    expect(here.handed()).toEqual([])
    for (const none of [{}, { allowedRecipients: ["sam@example.com"], killSwitch: true }]) {
      list(none)
      expect(await mac(works).run("account", "ensure")).toContain("It writes to nobody.")
    }
    const menu = (await mac(undefined, alone).connect()).replace(/\s+/g, " ")
    expect(menu).toMatch(/Mail ◌ not attached Off\. It gives the agent an address .*run: ouro connect mail --agent ada/)
  })

  it("refuses its flags where they do nothing", async () => {
    expect(() => parseOuroCommand(["connect", "teams", "--may-write", "a@example.com"])).toThrow("--may-write requires `ouro connect mail`")
    expect(() => parseOuroCommand(["connect", "teams", "--server-url", V1])).toThrow("--server-url requires `ouro connect imessage` or `ouro connect mail`")
    on("linux")
    for (const flag of [["--may-write", "a@example.com"], ["--rotate-missing-mail-keys"], ["--server-url", V1]]) {
      await expect(mac().connect("mail", ...flag)).rejects.toMatchObject({ code: "v1-only-flag", message: expect.stringContaining(flag[0]!) })
    }
    fs.writeFileSync(path.join(root, "bundle-meta.json"), "{}")
    await expect(mac().connect("mail", "--may-write", "a@example.com")).rejects.toMatchObject({ code: "usage", message: expect.stringContaining("--may-write works only for agents that run on ouro-v2") })
  })
})
