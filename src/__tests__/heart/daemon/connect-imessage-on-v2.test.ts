// `ouro connect imessage` for an agent on ouro-v2 on a Mac, where ouro-v2 sets BlueBubbles up itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const store = vi.hoisted(() => ({ vault: { ok: false, reason: "missing", itemPath: "x", error: "missing" } as Record<string, unknown> }))
vi.mock("../../../heart/runtime-credentials", async (original) => ({
  ...await original<Record<string, unknown>>(),
  refreshMachineRuntimeCredentialConfig: vi.fn(async () => store.vault),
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

beforeEach(() => {
  on("darwin")
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-imessage-v2-"))
  root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(root, { recursive: true })
  agentJson()
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  store.vault = { ok: false, reason: "missing", itemPath: "x", error: "missing" }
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
    promptSecret: vi.fn(async () => " typed "),
    fetchImpl: vi.fn(async () => new Response("{}")),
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
    expect(args.slice(0, 3)).toEqual(["senses", "--connect", "imessage"])
    expect(args.slice(-2)).toEqual(["--bundle", root])
    return [args.slice(3, -2).join(" "), options!.input]
  })
  return { deps, connect, handed }
}

const alone = { canAskPerson: () => false }
const cutOff = { ok: false, code: "sense_disconnected", says: "sense-imessage isn't connected" }
const works = { ok: true, code: "sense_ok", says: "last heard 2m ago" }
const onV1 = { ok: true, itemPath: "x", revision: "1", updatedAt: "", config: { bluebubbles: { serverUrl: "http://127.0.0.1:4321/", password: "from v1&" }, bluebubblesChannel: { port: 18888 } } }

describe("ouro connect imessage on ouro-v2", () => {
  it("asks only for the password, and leaves the rest to ouro-v2", async () => {
    const typed = mac()
    expect(await typed.connect("imessage")).toBe("")
    expect(typed.handed()).toEqual([["--listen 127.0.0.1:18790", "typed"]])
    expect(typed.deps.promptSecret).toHaveBeenCalledTimes(1)

    const file = path.join(dir, "password")
    fs.writeFileSync(file, "filed\n")
    const filed = mac(["imessage"], works, alone)
    await filed.connect("bluebubbles", "--api-key-file", file, "--server-url", "http://127.0.0.1:1111", "--port", "19000")
    expect(filed.handed()).toEqual([["--listen 127.0.0.1:19000 --server-url http://127.0.0.1:1111", "filed"]])
  })

  it("keeps the port it has", async () => {
    for (const [imessage, listen] of [[{ enabled: true, listen: "127.0.0.1:18777" }, "127.0.0.1:18777"], [{ enabled: true, port: 18778 }, "127.0.0.1:18778"]] as const) {
      agentJson({ senses: { imessage }, vault: {} })
      // v1's values are out of date for an agent that already texts on ouro-v2, and Return leaves that as it is.
      store.vault = onV1
      const here = mac(["imessage"], cutOff)
      await here.connect("imessage")
      expect(here.handed()).toEqual([[`--listen ${listen}`, "typed"]])
      // After a setup that stopped halfway, the command it names needs nobody to type.
      const again = mac(["imessage"], cutOff, alone)
      await again.connect("imessage", "--server-url", "http://127.0.0.1:1111", "--port", "18779")
      expect(again.handed()).toEqual([["--listen 127.0.0.1:18779 --server-url http://127.0.0.1:1111", "from v1&"]])
      const near = mac(["imessage"], cutOff, alone)
      await near.connect("imessage", "--port", "18779")
      expect(near.handed()).toEqual([["--listen 127.0.0.1:18779", "from v1&"]])
      expect(vi.mocked(near.deps.fetchImpl!).mock.calls[0]![0]).toMatch(/^http:\/\/127\.0\.0\.1:1234\//)
      // Another program there says nothing about the password.
      const other = mac(["imessage"], cutOff, { ...alone, fetchImpl: vi.fn(async () => new Response("", { status: 404 })) as unknown as typeof fetch })
      await expect(other.connect("imessage", "--port", "18779")).rejects.toMatchObject({ code: "needs-terminal" })
    }
  })

  it("sends the password nowhere but this Mac, and has ouro-v2 refuse another address", async () => {
    agentJson({ vault: {} })
    store.vault = onV1
    for (const url of ["http://192.168.1.20:1234", "https://127.0.0.1:1234", "http://127.0.0.1:1234@bubbles.example", "bubbles"]) {
      const here = mac([], undefined, alone)
      await here.connect("imessage", "--server-url", url)
      expect(here.deps.fetchImpl).not.toHaveBeenCalled()
      expect(here.handed()).toEqual([[`--listen 127.0.0.1:18888 --server-url ${url}`, "from v1&"]])
    }
  })

  it("goes on with what v1 used, and asks only when that password no longer works", async () => {
    agentJson({ senses: { bluebubbles: { enabled: true } }, vault: {} })
    store.vault = onV1
    const moved = ["--listen 127.0.0.1:18888 --server-url http://127.0.0.1:4321/"]
    const kept = mac(["bluebubbles"], cutOff, alone)
    await kept.connect("imessage")
    expect(kept.handed()).toEqual([[...moved, "from v1&"]])
    expect(vi.mocked(kept.deps.fetchImpl!).mock.calls[0]![0]).toBe("http://127.0.0.1:4321/api/v1/server/info?password=from%20v1%26")
    // ouro-v2 says best why BlueBubbles gives no answer.
    const silent = mac(["bluebubbles"], cutOff, { ...alone, fetchImpl: vi.fn(async () => { throw new Error("refused") }) as unknown as typeof fetch })
    await silent.connect("imessage")
    expect(silent.handed()).toEqual([[...moved, "from v1&"]])

    const old = mac(["bluebubbles"], cutOff, { fetchImpl: vi.fn(async () => new Response("", { status: 401 })) as unknown as typeof fetch })
    await old.connect("imessage")
    expect(old.handed()).toEqual([[...moved, "typed"]])

    expect((await mac(["bluebubbles"], cutOff, alone).connect()).replace(/\s+/g, " ")).toMatch(/It was on in v1, and isn't set up on ouro-v2 yet\. run: ouro connect imessage --agent ada/)
  })

  it("without a terminal, says how to pass the password, and that a locked vault may have it", async () => {
    await expect(mac([], undefined, alone).connect("imessage")).rejects.toMatchObject({
      code: "needs-terminal", message: expect.stringMatching(/run: ouro connect imessage --agent ada --api-key-file <path, or \/dev\/stdin>$/),
    })
    agentJson({ vault: {} })
    store.vault = { ok: false, reason: "unavailable", itemPath: "x", error: "it is locked." }
    await expect(mac([], undefined, alone).connect("imessage")).rejects.toThrow("can't be read: it is locked. To use that one: ouro vault unlock --agent ada")
    const typed = mac()
    await typed.connect("imessage")
    expect(typed.handed()).toEqual([["--listen 127.0.0.1:18790", "typed"]])
  })

  it("has a channel that is on try its service, and says what a person must put right", async () => {
    const shut = mac(["imessage"], { ok: false, code: "sense_probe_failed", says: "its live round trip failed: no connection", fix: "Open BlueBubbles on this agent's Mac" }, alone)
    await expect(shut.connect("imessage")).rejects.toMatchObject({
      code: "sense-not-working",
      message: expect.stringContaining("round trip failed: no connection. To fix it, open BlueBubbles on this agent's Mac. Nothing was changed."),
    })
    expect(vi.mocked(shut.deps.captureV2Command!).mock.calls.map(([args]) => args.slice(0, 2).join(" "))).toEqual(["senses --json", "doctor --json", "doctor --sense"])
    const engine = mac(["imessage"], { ok: false, code: "sense_probe_failed", says: "Its webhook is gone", fix: "run `ouro-v2 doctor --fix`" }, alone)
    await expect(engine.connect("imessage")).rejects.toThrow("Its webhook is gone. Nothing was changed.")
    // The menu shows every channel, and off ones have nothing to try.
    const menu = mac(["imessage"], works, alone)
    await menu.connect()
    expect(JSON.stringify(vi.mocked(menu.deps.captureV2Command!).mock.calls)).not.toContain("--sense")
    // An ouro-v2 too old to try one channel refuses the flag, and what it does know still counts.
    const old = mac(["imessage"], works)
    const answer = old.deps.captureV2Command!
    old.deps.captureV2Command = async (args) => args.includes("--sense") ? { exitCode: 2, stdout: "", stderr: "doctor does not accept --sense" } : answer(args)
    expect(await old.connect("imessage")).toContain("iMessage is set up. last heard 2m ago.")
  })

  it("asks for nothing when it works, and leaves another machine's alone", async () => {
    const here = mac(["imessage"], works)
    expect(await here.connect("imessage")).toBe("iMessage is set up. last heard 2m ago. When BlueBubbles' password changes, run: ouro connect imessage --agent ada --api-key-file <path, or /dev/stdin>")
    expect(await mac(["bluebubbles"], { ...works, runs_on: "new-mac" }).connect("imessage")).toBe("iMessage is set up. Runs on new-mac, so leave it off here.")
    expect(here.handed()).toEqual([])
  })

  it("offers it in the menu, under the name its commands take", async () => {
    const menu = (await mac([], undefined, alone).connect()).replace(/\s+/g, " ")
    expect(menu).toMatch(/iMessage ◌ not attached Off\. It needs BlueBubbles .*run: ouro connect imessage --agent ada/)
  })

  it("refuses its flags where they do nothing", async () => {
    const parse = (...args: string[]) => () => parseOuroCommand(["connect", ...args])
    expect(parse("a2a", "--server-url", "http://127.0.0.1:1")).toThrow("--server-url requires `ouro connect imessage`")
    expect(parse("mail", "--port", "1")).toThrow("--port requires `ouro connect a2a`, `ouro connect imessage` or `ouro connect teams`")
    expect(parse("imessage", "--host", "::1")).toThrow("--host requires `ouro connect a2a`")

    on("linux")
    await expect(mac().connect("imessage", "--server-url", "http://127.0.0.1:1")).rejects.toMatchObject({
      code: "v1-only-flag", message: expect.stringContaining("Without it, run: ouro connect imessage --agent ada"),
    })
    fs.writeFileSync(path.join(root, "bundle-meta.json"), "{}")
    for (const flag of ["--server-url", "--port"]) {
      await expect(mac().connect("imessage", flag, "1")).rejects.toMatchObject({ code: "usage", message: expect.stringContaining(`${flag} works only for agents that run on ouro-v2`) })
    }
  })
})
