// The rest of `ouro a2a` for an agent on ouro-v2: its card and DID are the ones it serves, never ones v1 would make up.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { createDefaultOuroCliDeps, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import * as identity from "../../../heart/identity"

vi.mock("../../../a2a/key-store", () => ({
  a2aKeySlot: () => { throw new Error("a v2 agent's key must not be looked for, or made") },
  a2aKeySlotAt: () => null,
}))

let dir = ""
let root = ""
beforeEach(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-a2a-rest-"))
  root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(path.join(root, "a2a"), { recursive: true })
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  listens()
})
afterEach(() => fs.rmSync(dir, { recursive: true, force: true }))

function listens(listen?: string) {
  const lane = { provider: "minimax", model: "M3" }
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, outward: lane, inner: lane, senses: { a2a: { enabled: Boolean(listen), listen } } }))
}

/** `ouro a2a …` where the agent serves `card`, or where nothing answers. */
function a2a(card?: Record<string, unknown>) {
  const fetchImpl = vi.fn(async () => {
    if (!card) throw new Error("refused")
    return { json: async () => card } as Response
  })
  const deps = { socketPath: "/tmp/ouro-test.sock", bundlesRoot: path.join(dir, "AgentBundles"), homeDir: dir, writeStdout: vi.fn(), fetchImpl, setExitCode: vi.fn() } as unknown as OuroCliDeps
  const run = async (...words: string[]) => {
    const gated = gateCommandArgs(["a2a", ...words], false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  return { run, fetchImpl, deps }
}

const served = { name: "ada", did: "did:key:z1", url: "https://ada.example/", version: "2.0.0" }

describe("ouro a2a card for an agent on ouro-v2", () => {
  it.each([
    { flags: [] },
    { flags: ["--json"] },
    { flags: ["--base-url", "https://new.example", "--json"] },
  ])("refuses a mistyped agent before making or fetching a card: $flags", async ({ flags }) => {
    const caller = a2a(served)
    await expect(caller.run("card", "--agent", "ad", ...flags)).rejects.toMatchObject({
      code: "no-agent",
      message: "There is no agent named ad here. Agents here: ada.",
    })
    expect(caller.fetchImpl).not.toHaveBeenCalled()
    expect(caller.deps.writeStdout).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(dir, "AgentBundles", "ad.ouro"))).toBe(false)
  })

  it("refuses a name in an empty home, and explains how to add an agent", async () => {
    fs.rmSync(path.join(dir, "AgentBundles"), { recursive: true })
    const caller = a2a(served)
    await expect(caller.run("card", "--agent", "ada")).rejects.toMatchObject({
      code: "no-agent",
      message: expect.stringContaining("Run `ouro` to hatch one or `ouro clone <remote>` to add an existing agent."),
    })
    expect(caller.fetchImpl).not.toHaveBeenCalled()
    expect(caller.deps.writeStdout).not.toHaveBeenCalled()
  })

  it("checks the name against the bundles root the real CLI starts with", async () => {
    const bundlesRoot = path.join(dir, "AgentBundles")
    fs.mkdirSync(path.join(bundlesRoot, "notes"))
    const defaultRoot = vi.spyOn(identity, "getAgentBundlesRoot").mockReturnValue(bundlesRoot)
    const caller = a2a(served)
    caller.deps.bundlesRoot = createDefaultOuroCliDeps().bundlesRoot
    try {
      await expect(caller.run("card", "--agent", "ad")).rejects.toMatchObject({
        code: "no-agent",
        message: "There is no agent named ad here. Agents here: ada.",
      })
      expect(caller.fetchImpl).not.toHaveBeenCalled()
      expect(caller.deps.writeStdout).not.toHaveBeenCalled()
    } finally {
      defaultRoot.mockRestore()
    }
  })

  it.each([false, true])("refuses a folder without an agent config, even with a v2 marker: %s", async (marked) => {
    const missing = path.join(dir, "AgentBundles", "missing.ouro")
    fs.mkdirSync(missing)
    if (marked) fs.writeFileSync(path.join(missing, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
    const caller = a2a(served)
    await expect(caller.run("card", "--agent", "missing")).rejects.toMatchObject({
      code: "no-agent",
      message: "There is no agent named missing here. Agents here: ada.",
    })
    expect(caller.fetchImpl).not.toHaveBeenCalled()
    expect(caller.deps.writeStdout).not.toHaveBeenCalled()
  })

  it("lists configured agents even when none would be offered for startup", async () => {
    const configPath = path.join(root, "agent.json")
    const config = JSON.parse(fs.readFileSync(configPath, "utf-8"))
    fs.writeFileSync(configPath, JSON.stringify({ ...config, enabled: false }))
    for (const [name, kind] of [["guide", "library"], ["legacy", undefined]]) {
      const bundle = path.join(dir, "AgentBundles", `${name}.ouro`)
      fs.mkdirSync(bundle)
      fs.writeFileSync(path.join(bundle, "agent.json"), JSON.stringify({ version: 1, kind }))
    }
    await expect(a2a(served).run("card", "--agent", "ad")).rejects.toMatchObject({
      code: "no-agent",
      message: "There is no agent named ad here. Agents here: ada, guide, legacy.",
    })
  })

  it.each(["v1", "v2"])("names and reads a linked bundle on %s", async (engine) => {
    listens("127.0.0.1:18999")
    if (engine === "v1") fs.rmSync(path.join(root, "bundle-meta.json"))
    const kept = path.join(dir, "kept")
    fs.renameSync(root, kept)
    fs.symlinkSync(kept, root, process.platform === "win32" ? "junction" : "dir")
    const caller = a2a(served)
    await expect(caller.run("card", "--agent", "ad")).rejects.toMatchObject({
      code: "no-agent",
      message: "There is no agent named ad here. Agents here: ada.",
    })
    expect(caller.fetchImpl).not.toHaveBeenCalled()
    expect(caller.deps.writeStdout).not.toHaveBeenCalled()
    const card = JSON.parse(await caller.run("card", "--agent", "ada", "--json"))
    expect(card.name).toBe("ada")
    if (engine === "v2") expect(card).toEqual(served)
    else expect(card.supportedInterfaces[0].url).toMatch(/^http:\/\/127\.0\.0\.1:/)
  })

  it.each([{ enabled: false }, { kind: "library" }])("still fetches an explicitly named agent's card: %j", async (overrides) => {
    listens("127.0.0.1:18999")
    const configPath = path.join(root, "agent.json")
    const config = JSON.parse(fs.readFileSync(configPath, "utf-8"))
    fs.writeFileSync(configPath, JSON.stringify({ ...config, ...overrides }))
    expect(JSON.parse(await a2a(served).run("card", "--agent", "ada", "--json"))).toEqual(served)
  })

  it("shows the card the agent serves, and who can open it", async () => {
    listens("127.0.0.1:18999")
    expect(await a2a(served).run("card", "--agent", "ada")).toBe("card: https://ada.example/.well-known/agent-card.json\ndid: did:key:z1\nGive the card's address to other agents.")
    expect(await a2a({ ...served, url: "http://127.0.0.1:18999" }).run("card")).toContain("Only agents on this machine can open that card. For others, run: ouro connect a2a --agent ada --public-url <https address that leads here>")
    expect(await a2a({ ...served, url: null }).run("card")).toBe("did: did:key:z1\nIt is reached through its relay, so other agents need the DID.")
    expect(JSON.parse(await a2a(served).run("card", "--json"))).toEqual(served)
  })

  it("makes no card up", async () => {
    await expect(a2a(served).run("card")).rejects.toMatchObject({ code: "a2a-off", message: expect.stringMatching(/Run: ouro connect a2a --agent ada$/) })
    listens("127.0.0.1:18999")
    await expect(a2a().run("card")).rejects.toMatchObject({ code: "a2a-silent", message: expect.stringMatching(/127\.0\.0\.1:18999.*Run: ouro doctor --agent ada$/) })
    const other = a2a(served)
    await expect(other.run("card", "--base-url", "https://new.example")).rejects.toMatchObject({ code: "v1-only-flag", message: expect.stringMatching(/run: ouro connect a2a --agent ada --public-url .https:\/\/new\.example.$/) })
    await expect(other.run("card", "--base-url", "http://10.0.0.5:18789")).rejects.toThrow("--public-url <https address that leads here>")
    expect(other.fetchImpl).not.toHaveBeenCalled()
  })
})

describe("ouro a2a identity for an agent on ouro-v2", () => {
  it("gives the DID the agent publishes, and makes no key", async () => {
    await expect(a2a().run("identity", "--agent", "ada")).rejects.toMatchObject({ code: "a2a-off" })
    fs.writeFileSync(path.join(root, "a2a", "public-identity.json"), JSON.stringify({ did: "did:key:z1" }))
    expect(await a2a().run("identity", "--agent", "ada")).toBe("did: did:key:z1")
    expect(JSON.parse(await a2a().run("identity", "--agent", "ada", "--json"))).toEqual({ did: "did:key:z1", agent: "ada" })
  })

  it("names the program that changes its key, and what to do around it", async () => {
    await expect(a2a().run("identity", "--agent", "ada", "--change-key")).rejects.toMatchObject({ code: "a2a-off" })
    fs.writeFileSync(path.join(root, "a2a", "public-identity.json"), JSON.stringify({ did: "did:key:z1" }))
    await expect(a2a().run("identity", "--agent", "ada", "--change-key")).rejects.toMatchObject({
      code: "runs-on-v2",
      message: expect.stringMatching(/Run:\nsense-a2a identity --agent-name ada --keep-off-keychain did:key:z1\nsense-a2a identity --agent-name ada --change-key .*ada\.ouro\nDo what that prints .*run: ouro restart --agent ada$/),
    })
    fs.mkdirSync(path.join(dir, ".ouro-cli", "a2a", "identities", "ada.identity"), { recursive: true })
    await expect(a2a().run("identity", "--agent", "ada", "--change-key")).rejects.toMatchObject({ message: expect.not.stringContaining("--keep-off-keychain") })
  })
})

describe("ouro a2a relay", () => {
  const relay = (code: number | null) => {
    const runA2AProgram = vi.fn(async () => code)
    const setExitCode = vi.fn()
    const deps = { socketPath: "/tmp/ouro-test.sock", bundlesRoot: path.join(dir, "AgentBundles"), homeDir: dir, writeStdout: vi.fn(), setExitCode, runA2AProgram } as unknown as OuroCliDeps
    return { runA2AProgram, setExitCode, run: (...words: string[]) => runOuroCli(["a2a", "relay", ...words], deps) }
  }

  it("joins and leaves for the agent named or the only one", async () => {
    const ok = relay(0)
    await ok.run("join", "https://relay.example", "--agent", "ada")
    await ok.run("leave", "--identity-id", "old", "--plaintext-key-dir", "/keys")
    expect(ok.runA2AProgram.mock.calls).toEqual([[["join-relay", "https://relay.example", "--bundle", root]], [["leave-relay", "--bundle", root, "--identity-id", "old", "--plaintext-key-dir", "/keys"]]])
    expect(ok.setExitCode).not.toHaveBeenCalled()
    const refused = relay(1)
    await refused.run("leave")
    expect(refused.setExitCode).toHaveBeenCalledWith(1)
  })

  it("says what is missing, and refuses an agent on v1", async () => {
    await expect(relay(null).run("leave")).rejects.toMatchObject({ code: "v2-missing" })
    fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ runtimeVersion: "1.0.0" }))
    const v1 = relay(0)
    await expect(v1.run("leave", "--agent", "ada")).rejects.toMatchObject({ code: "needs-v2" })
    await expect(v1.run("leave", "--agent", "nobody")).rejects.toMatchObject({ code: "no-agent" })
    expect(v1.runA2AProgram).not.toHaveBeenCalled()
  })

  it.each([[[]], [["join"]], [["join", "--identity-id", "old"]], [["leave", "https://relay.example"]], [["leave", "--identity-id"]], [["join", "https://a.example", "https://b.example"]], [["leave", "--force"]]])("refuses %j", async (words) => {
    await expect(relay(0).run(...words)).rejects.toThrow("Usage: ouro a2a relay join <url>")
  })
})

it.each([
  [["escalation", "grant", "--friend", "f1", "--did", "did:key:z2", "--why", "Ari asked"], "friend list"],
  [["delegated-commands", "revoke", "--friend", "f1"], "friend list"],
  [["delegated-commands", "list"], "friend list"],
  [["serve", "--why", "Ari asked"], "connect a2a"],
])("ouro a2a %s says what an agent on ouro-v2 has instead", async (words, next) => {
  await expect(a2a().run(...words)).rejects.toMatchObject({ code: "runs-on-v2", message: expect.stringMatching(new RegExp(`^ada runs on ouro-v2, which .*Run: ouro ${next} --agent ada$`)) })
})
