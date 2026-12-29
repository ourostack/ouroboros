// `ouro connect a2a` for an agent on ouro-v2 on a Mac, where ouro-v2 sets the channel up itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"

const store = vi.hoisted(() => ({
  key: null as string | null,
  vault: { ok: false, reason: "missing", error: "no item" } as Record<string, unknown>,
  get: vi.fn<(item: string) => Promise<{ domain: string } | null>>(),
}))
vi.mock("../../../repertoire/credential-access", async (original) => ({
  ...await original<Record<string, unknown>>(),
  getCredentialStore: () => ({ get: store.get }),
}))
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
import { refreshMachineRuntimeCredentialConfig } from "../../../heart/runtime-credentials"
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
  store.get.mockReset().mockResolvedValue(null)
  vi.mocked(refreshMachineRuntimeCredentialConfig).mockClear()
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-a2a-v2-"))
  root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(path.join(root, "a2a"), { recursive: true })
  fs.mkdirSync(path.join(dir, ".ouro-cli"))
  // Early v2 wrote the shared ID without dates. Looking for v1's config must not repair the file.
  fs.writeFileSync(path.join(dir, ".ouro-cli", "machine.json"), JSON.stringify({ schemaVersion: 1, machineId: "machine_test", hostnameAliases: [] }))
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
const keyId = `z6Mk${"a".repeat(44)}`
const published = `did:key:${keyId}`
const item = `runtime/a2a-keys/${keyId}`

describe("ouro connect a2a on ouro-v2", () => {
  describe("changing the port of an agent with a published DID", () => {
    const listen = "127.0.0.1:18961"
    const senses = { a2a: { enabled: true, listen } }
    const vault = { email: "ada@example.com" }

    async function refused(why: RegExp, machine = path.join(dir, ".ouro-cli", "machine.json")) {
      known(published)
      const jobs = path.join(dir, "Library", "LaunchAgents")
      fs.mkdirSync(jobs, { recursive: true })
      const job = path.join(jobs, "bot.ouro.v2.ada.a2a.plist")
      fs.writeFileSync(job, JSON.stringify({ ProgramArguments: ["sense-a2a", "--listen", listen] }))
      const snapshot = () => [
        job, path.join(root, "agent.json"), path.join(root, "a2a", "public-identity.json"), machine,
      ].map((file) => fs.readFileSync(file))
      const before = snapshot()
      const here = mac(works)
      const result = here.connect("a2a", "--port", "18962")
      await expect(result).rejects.toMatchObject({ code: "a2a-key-unsettled", message: expect.stringMatching(why) })
      await expect(result).rejects.toThrow("Nothing was changed")
      expect(here.runV2Command).not.toHaveBeenCalled()
      expect(here.deps.captureV2Command).not.toHaveBeenCalled()
      expect(here.fetchImpl).not.toHaveBeenCalled()
      expect(here.deps.writeStdout).not.toHaveBeenCalled()
      expect(snapshot()).toEqual(before)
      expect(store.key).toBeNull()
    }

    it.each(["no vault", "no machine config", "no key"])("keeps the working job and names the key to restore: %s", async (missing) => {
      agentJson({ senses, vault: missing === "no vault" ? undefined : vault })
      if (missing === "no key") store.vault = { ok: true, config: { a2a: { port: 18961 } } }
      await refused(new RegExp(`^(?!.*lock).*key for ${published} is missing.*sense-a2a identity --identity-id ada --move-key-file`, "i"))
      if (missing === "no vault") {
        expect(refreshMachineRuntimeCredentialConfig).not.toHaveBeenCalled()
        expect(store.get).not.toHaveBeenCalled()
      } else {
        expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalledWith("ada", "machine_test")
        expect(store.get.mock.calls).toEqual([[item]])
      }
    })

    it("does not mistake a broken agent.json for an agent without a vault", async () => {
      fs.writeFileSync(path.join(root, "agent.json"), "{")
      await refused(/couldn't read .*agent\.json/i)
      expect(refreshMachineRuntimeCredentialConfig).not.toHaveBeenCalled()
      expect(store.get).not.toHaveBeenCalled()
    })

    it("distinguishes an unreadable machine config from a missing one", async () => {
      agentJson({ senses, vault })
      store.vault = { ok: false, reason: "unavailable", error: "vault is locked." }
      await refused(/vault is locked.*ouro vault unlock --agent ada/)
      expect(store.get).not.toHaveBeenCalled()
    })

    it("does not declare the key missing or repair a malformed machine ID", async () => {
      agentJson({ senses, vault })
      fs.writeFileSync(path.join(dir, ".ouro-cli", "machine.json"), "{}")
      await refused(/couldn't check.*did:key:.*machine\.json/i)
      expect(refreshMachineRuntimeCredentialConfig).not.toHaveBeenCalled()
      expect(store.get.mock.calls).toEqual([[item]])
    })

    it("does not treat an inaccessible machine ID as absent", async () => {
      agentJson({ senses, vault })
      const folder = path.join(dir, ".ouro-cli")
      fs.renameSync(folder, path.join(dir, "saved"))
      fs.writeFileSync(folder, "not a directory")
      await refused(/couldn't check.*did:key:.*machine\.json/i, folder)
      expect(store.get.mock.calls).toEqual([[item]])
    })

    it("does not create a machine ID on refusal", async () => {
      agentJson({ senses, vault })
      const machine = path.join(dir, ".ouro-cli", "machine.json")
      fs.rmSync(machine)
      known(published)
      const here = mac(works)
      await expect(here.connect("a2a", "--port", "18962")).rejects.toThrow(`key for ${published} is missing`)
      expect(here.runV2Command).not.toHaveBeenCalled()
      expect(fs.existsSync(machine)).toBe(false)
    })

    it("does not claim a key is missing when the vault lookup failed", async () => {
      agentJson({ senses, vault })
      store.get.mockRejectedValue(new Error("vault unavailable"))
      await refused(/couldn't check.*did:key:.*vault.*ouro vault status --agent ada/i)
      expect(store.get.mock.calls).toEqual([[item]])
    })
  })

  it("lets v2 restore the published key even without v1 machine config or a local machine ID", async () => {
    known(published)
    agentJson({ vault: { email: "ada@example.com" } })
    store.get.mockResolvedValue({ domain: item })
    const here = mac(works)
    await here.connect("a2a", "--port", "18962")
    const machine = path.join(dir, ".ouro-cli", "machine.json")
    fs.writeFileSync(machine, "{")
    await expect(here.connect("a2a", "--port", "18964")).rejects.toMatchObject({
      code: "v1-vault-unread",
      message: expect.stringMatching(/machine\.json.*unreadable or invalid. Nothing was changed.*\nTo go on without it, give all of --host, --port and --public-url\.$/),
    })
    await here.connect("a2a", "--host", "127.0.0.1", "--port", "18964", "--public-url", "https://ada.example")
    expect(fs.readFileSync(machine, "utf8")).toBe("{")
    fs.rmSync(machine)
    await here.connect("a2a", "--port", "18963")
    expect(fs.existsSync(machine)).toBe(false)
    expect(store.get.mock.calls).toEqual([[item], [item], [item], [item]])
    expect(store.key).toBeNull()
    expect(here.asked()).toEqual(["--listen 127.0.0.1:18962", "--listen 127.0.0.1:18964 --public-url https://ada.example", "--listen 127.0.0.1:18963"])
  })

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

  it("leaves the agent unchanged when its saved address cannot be read", async () => {
    const own = await key()
    known(own.did)
    store.key = own.seed
    agentJson({ vault: { email: "ada@example.com" } })
    store.vault = { ok: false, reason: "unavailable", error: "vault is locked." }
    const files = [path.join(root, "agent.json"), path.join(root, "a2a", "public-identity.json"), path.join(dir, ".ouro-cli", "machine.json")]
    const before = files.map((file) => fs.readFileSync(file))
    const here = mac()

    for (const args of [[], ["--host", "0.0.0.0", "--port", "19000"], ["--public-url", "https://ada.example"], ["--port", "19000", "--public-url", "https://ada.example"]]) {
      await expect(here.connect("a2a", ...args)).rejects.toMatchObject({
        code: "v1-vault-unread",
        message: expect.stringMatching(/^The address other agents reach ada at.*vault is locked.*Nothing was changed.*ouro vault unlock --agent ada\nTo go on without it, give all of --host, --port and --public-url\.$/),
      })
    }
    expect(here.runV2Command).not.toHaveBeenCalled()
    expect(here.deps.writeStdout).not.toHaveBeenCalled()
    expect(files.map((file) => fs.readFileSync(file))).toEqual(before)
    fs.writeFileSync(files[2], "{")
    await expect(here.connect("a2a")).rejects.toMatchObject({ code: "v1-vault-unread", message: expect.stringContaining(files[2]) })
    expect(here.runV2Command).not.toHaveBeenCalled()
    expect(store.key).toBe(own.seed)
  })

  it("uses defaults when no address is saved, and needs no vault when the whole address is given", async () => {
    const own = await key()
    known(own.did)
    store.key = own.seed
    agentJson({ vault: { email: "ada@example.com" } })
    const here = mac()

    await here.connect("a2a")
    store.vault = { ok: false, reason: "unavailable", error: "vault is locked." }
    vi.mocked(refreshMachineRuntimeCredentialConfig).mockClear()
    await here.connect("a2a", "--host", "0.0.0.0", "--port", "19000", "--public-url", "https://ada.example")
    expect(refreshMachineRuntimeCredentialConfig).not.toHaveBeenCalled()
    expect(here.asked()).toEqual([
      `--listen 127.0.0.1:${defaultA2APort("ada")}`,
      "--listen 0.0.0.0:19000 --public-url https://ada.example",
    ])
  })

  it("uses an existing v2 listener without reading the saved v1 address", async () => {
    const own = await key()
    known(own.did)
    store.key = own.seed
    agentJson({ vault: { email: "ada@example.com" }, senses: { a2a: { enabled: true, listen: "127.0.0.1:18999" } } })
    store.vault = { ok: false, reason: "unavailable", error: "vault is locked." }
    const here = mac(works)
    await here.connect("a2a", "--port", "19000")
    expect(here.asked()).toEqual(["--listen 127.0.0.1:19000"])
    expect(refreshMachineRuntimeCredentialConfig).not.toHaveBeenCalled()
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
    // With the key settled it is not copied again.
    await moved.connect("a2a")
    await moved.connect("a2a", "--port", "18999")
    store.vault = { ok: false, reason: "unavailable", error: "vault is locked." }
    await expect(moved.connect("a2a")).rejects.toThrow(/vault is locked/)
    expect(moved.asked()).toEqual([...Array(2).fill("--listen 127.0.0.1:18888 --public-url https://ada.example"), "--listen 127.0.0.1:18999 --public-url https://ada.example"])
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
    expect(store.get).not.toHaveBeenCalled()
    known(published)
    store.vault = { ok: true, config: { a2a: { identity: { ed25519Seed: (await key()).seed } } } }
    await expect(here.connect("a2a")).rejects.toThrow(`key for ${published} is missing`)
    expect(here.runV2Command).toHaveBeenCalledTimes(1)
    store.get.mockResolvedValue({ domain: item })
    await here.connect("a2a")
    expect(store.get.mock.calls).toEqual([[item], [item]])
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
    const add = " Before another agent can write, add it here: `ouro a2a onboard --agent ada"
    expect(await direct.connect("a2a")).toBe(`Other agents (A2A) is set up. last heard 2m ago. Share its card: https://ada.example/.well-known/agent-card.json.${add} --card-url <the other agent's card URL>\`.${more}`)
    expect(direct.fetchImpl).toHaveBeenCalledWith("http://127.0.0.1:18999/.well-known/agent-card.json", expect.anything())
    expect(direct.runV2Command).not.toHaveBeenCalled()
    expect(await mac(works, { did: "did:key:z1", url: null }).connect("a2a")).toContain(`through its relay, as did:key:z1.${add} --did <the other agent's DID> --name <name>\`.`)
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
