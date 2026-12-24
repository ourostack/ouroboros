// `ouro connect a2a` for an agent on ouro-v2 on a Mac, where ouro-v2 sets the channel up itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"

const store = vi.hoisted(() => ({ key: null as string | null, vault: { ok: false, reason: "missing", error: "no item" } as Record<string, unknown> }))
vi.mock("../../../a2a/key-store", () => ({
  a2aKeySlot: () => ({ kind: "macos-keychain", describe: "macos-keychain (test)", read: () => store.key, add: (seed: string) => { store.key = seed } }),
  a2aKeySlotAt: () => null,
}))
vi.mock("../../../heart/runtime-credentials", async (original) => ({
  ...await original<Record<string, unknown>>(),
  refreshMachineRuntimeCredentialConfig: vi.fn(async () => store.vault),
}))
import { didKeyIdentityFromEd25519, ready } from "@ouro.bot/friends/a2a-client"
import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { defaultA2APort } from "../../../a2a/config"

const platform = Object.getOwnPropertyDescriptor(process, "platform")!
let dir = ""
let root = ""

function agentJson(over: Record<string, unknown> = {}) {
  const lane = { provider: "minimax", model: "M3" }
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, outward: lane, inner: lane, ...over }))
}

beforeEach(() => {
  Object.defineProperty(process, "platform", { ...platform, value: "darwin" })
  store.key = null
  store.vault = { ok: false, reason: "missing", error: "no item" }
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-a2a-v2-"))
  root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(path.join(root, "a2a"), { recursive: true })
  agentJson()
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
})

afterEach(() => {
  Object.defineProperty(process, "platform", platform)
  fs.rmSync(dir, { recursive: true, force: true })
})

async function key() {
  const sodium = await ready()
  const raw = sodium.randombytes_buf(32)
  const { publicKey, privateKey } = sodium.crypto_sign_seed_keypair(raw)
  return { seed: Buffer.from(raw).toString("base64url"), did: didKeyIdentityFromEd25519({ sodium, ed25519Pub: publicKey, ed25519Priv: privateKey }).did }
}
const known = (did: string) => fs.writeFileSync(path.join(root, "a2a", "public-identity.json"), JSON.stringify({ did }))

/** A Mac where doctor says `sense` of A2A, or where it is off; `card` is what the agent serves. */
function mac(sense?: { ok: boolean; code: string; says: string; runs_on?: string }, card?: unknown) {
  const captureV2Command = vi.fn(async ([name]: string[]) => {
    const data = name === "senses" ? { senses: [{ id: "a2a", enabled: Boolean(sense) }] }
      : name === "doctor" ? { senses: sense ? [{ sense: "a2a", runs_on: null, ...sense }] : [] }
        : name === "auth" ? { configured: true }
          : { lanes: [{ lane: "outward", provider: "minimax", model: "M3", answered_ms: 1, error: null }] }
    return { exitCode: 0, stdout: JSON.stringify({ data }), stderr: "" }
  })
  const runV2Command = vi.fn(async (): Promise<number | null> => 0)
  const fetchImpl = vi.fn(async () => {
    if (card === undefined) throw new Error("refused")
    return { json: async () => card } as Response
  })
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
    canAskPerson: () => false,
    setExitCode: vi.fn(),
    captureV2Command,
    runV2Command,
    fetchImpl,
  } as unknown as OuroCliDeps
  const connect = async (...args: string[]) => {
    const gated = gateCommandArgs(["connect", ...args, "--agent", "ada"], false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  const asked = () => (runV2Command.mock.calls as unknown as Array<[string, string[]]>).map(([, args]) => args.slice(3).join(" ").replace(` --bundle ${root}`, ""))
  return { deps, connect, runV2Command, asked, fetchImpl }
}

const works = { ok: true, code: "sense_ok", says: "last heard 2m ago" }
const cutOff = { ok: false, code: "sense_disconnected", says: "sense-a2a isn't connected" }

describe("ouro connect a2a on ouro-v2", () => {
  it("listens where it is told, and keeps what isn't said", async () => {
    const fresh = mac()
    await fresh.connect("a2a")
    expect(fresh.runV2Command.mock.calls[0]).toEqual(["senses", ["senses", "--connect", "a2a", "--listen", `127.0.0.1:${defaultA2APort("ada")}`, "--bundle", root]])

    agentJson({ senses: { a2a: { enabled: true, listen: "[::1]:18999" } } })
    const on = mac(works)
    await on.connect("a2a", "--public-url", "https://ada.example/")
    await on.connect("a2a", "--port", "19000")
    await on.connect("a2a", "--host", "::")
    expect(on.asked()).toEqual(["--listen [::1]:18999 --public-url https://ada.example", "--listen [::1]:19000", "--listen [::]:18999"])
  })

  it("stays the agent others know, at the address it had on v1", async () => {
    const own = await key()
    known(own.did)
    agentJson({ vault: { email: "ada@example.com" } })
    store.vault = { ok: true, config: { a2a: { identity: { ed25519Seed: own.seed }, host: "127.0.0.1", port: 18888, publicUrl: "https://ada.example" } } }
    const moved = mac()
    await moved.connect("a2a")
    expect(store.key).toBe(own.seed)
    expect(moved.deps.writeStdout).toHaveBeenCalledWith(expect.stringMatching(/^Copied ada's A2A key from its vault to macos-keychain \(test\)/))
    // With the key settled it is not copied again, and an unreadable vault stops nothing.
    await moved.connect("a2a")
    store.vault = { ok: false, reason: "unavailable", error: "vault is locked." }
    await moved.connect("a2a")
    expect(moved.asked()).toEqual([...Array(2).fill("--listen 127.0.0.1:18888 --public-url https://ada.example"), `--listen 127.0.0.1:${defaultA2APort("ada")}`])
    expect(moved.deps.writeStdout).toHaveBeenCalledTimes(1)
  })

  it("changes nothing when its key could change who it is", async () => {
    const [own, other] = [await key(), await key()]
    agentJson({ vault: { email: "ada@example.com" } })
    const here = mac()
    const refused = async (why: RegExp) => {
      await expect(here.connect("a2a")).rejects.toMatchObject({ code: "a2a-key-unsettled", message: expect.stringMatching(why) })
      expect(here.runV2Command).not.toHaveBeenCalled()
    }
    store.vault = { ok: false, reason: "unavailable", error: "vault is locked." }
    await refused(/vault is locked\. Nothing was changed\. Run: ouro vault unlock --agent ada$/)

    store.key = other.seed
    known(own.did)
    await refused(new RegExp(`publishes ${own.did}, but .* keeps the key of ${other.did}`))

    fs.rmSync(path.join(root, "a2a", "public-identity.json"))
    store.vault = { ok: true, config: { a2a: { identity: { ed25519Seed: own.seed } } } }
    await refused(/Nothing was changed/)
    expect(store.key).toBe(other.seed)
  })

  it("leaves a key changed since on ouro-v2 to ouro-v2, and a first key too", async () => {
    agentJson({ vault: { email: "ada@example.com" } })
    const here = mac()
    await here.connect("a2a")
    known((await key()).did)
    store.vault = { ok: true, config: { a2a: { identity: { ed25519Seed: (await key()).seed } } } }
    await here.connect("a2a")
    expect(store.key).toBeNull()
    expect(here.runV2Command).toHaveBeenCalledTimes(2)

    store.key = (await key()).seed
    fs.rmSync(path.join(root, "a2a", "public-identity.json"))
    store.vault = { ok: true, config: { a2a: { identity: { ed25519Seed: store.key } } } }
    await here.connect("a2a")
    expect(here.deps.writeStdout).not.toHaveBeenCalled()
  })

  it("leaves a key kept off the keychain alone, whatever the keychain holds", async () => {
    agentJson({ vault: { email: "ada@example.com" } })
    store.key = (await key()).seed
    known((await key()).did)
    fs.mkdirSync(path.join(dir, ".ouro-cli", "a2a", "identities", "ada.identity"), { recursive: true })
    const here = mac()
    await here.connect("a2a")
    expect(here.asked()).toEqual([`--listen 127.0.0.1:${defaultA2APort("ada")}`])
  })

  it("gives the card once it works, and how to reach agents elsewhere", async () => {
    agentJson({ senses: { a2a: { enabled: true, listen: "0.0.0.0:18999" } } })
    const more = " For agents on other machines, or when that address changes, run: ouro connect a2a --agent ada --public-url <https address that leads here>"
    const direct = mac(works, { did: "did:key:z1", url: "https://ada.example/x" })
    expect(await direct.connect("a2a")).toBe(`Other agents (A2A) is set up. last heard 2m ago. Other agents need its card: https://ada.example/.well-known/agent-card.json${more}`)
    expect(direct.fetchImpl).toHaveBeenCalledWith("http://127.0.0.1:18999/.well-known/agent-card.json", expect.anything())
    expect(await mac(works, { did: "did:key:z1", url: null }).connect("a2a")).toContain("through its relay, as did:key:z1.")
    for (const nothing of [undefined, {}]) expect(await mac(works, nothing).connect("a2a")).toBe(`Other agents (A2A) is set up. last heard 2m ago.${more}`)
    expect(await mac({ ...works, runs_on: "new-mac" }).connect("a2a")).toBe("Other agents (A2A) is set up. Runs on new-mac, so leave it off here.")
  })

  it("sets a broken one up again without asking, unless the agent is down or another machine has it", async () => {
    const broken = mac(cutOff)
    await broken.connect("a2a")
    expect(broken.deps.writeStdout).toHaveBeenCalledWith(expect.stringMatching(/isn't connected\. Setting it up again\.$/))
    expect(broken.runV2Command).toHaveBeenCalledTimes(1)

    for (const [sense, why] of [
      [{ ok: false, code: "daemon_not_running", says: "no daemon" }, /Run: ouro up --agent ada\nTo set it up again: ouro connect a2a/],
      [{ ...cutOff, runs_on: "new-mac" }, /only if it is gone from new-mac: ouro connect a2a --agent ada --public-url/],
    ] as const) {
      const here = mac(sense)
      await expect(here.connect("a2a")).rejects.toMatchObject({ code: "sense-not-working", message: expect.stringMatching(why) })
      expect(here.runV2Command).not.toHaveBeenCalled()
    }
  })

  it("is offered in the menu, and off a Mac its address is part of the steps by hand", async () => {
    const menu = (await mac().connect()).replace(/\s+/g, " ")
    expect(menu).toMatch(/Other agents \(A2A\) ◌ not attached Off\. It lets other agents write to this one\. .*run: ouro connect a2a --agent ada/)
    Object.defineProperty(process, "platform", { ...platform, value: "linux" })
    await expect(mac().connect("a2a", "--port", "19000")).rejects.toMatchObject({ code: "v1-only-flag" })
    await expect(mac().connect("a2a")).rejects.toMatchObject({ code: "sense-not-set-up" })
  })
})
