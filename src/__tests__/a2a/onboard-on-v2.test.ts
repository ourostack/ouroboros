// `ouro a2a onboard` for an agent on ouro-v2, which answers only the agents its peers file lists.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { didKeyIdentityFromEd25519, ready } from "@ouro.bot/friends/a2a-client"
import { runOuroCli, type OuroCliDeps } from "../../heart/daemon/daemon-cli"

let dir = ""
let root = ""
let did = ""
let otherDid = ""
const peersFile = () => path.join(root, "state", "senses", "a2a", "peers.json")
const peers = () => JSON.parse(fs.readFileSync(peersFile(), "utf-8")) as unknown
const friends = () => fs.existsSync(path.join(root, "friends")) ? fs.readdirSync(path.join(root, "friends")).filter((f) => f.endsWith(".json") && !f.startsWith("_")) : []
function list(value: unknown) {
  fs.mkdirSync(path.dirname(peersFile()), { recursive: true })
  fs.writeFileSync(peersFile(), typeof value === "string" ? value : JSON.stringify(value))
}

beforeEach(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-onboard-v2-"))
  root = path.join(dir, "ada.ouro")
  fs.mkdirSync(root)
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true }))
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  const sodium = await ready()
  const newDid = () => {
    const { publicKey, privateKey } = sodium.crypto_sign_keypair()
    return didKeyIdentityFromEd25519({ sodium, ed25519Pub: publicKey, ed25519Priv: privateKey }).did
  }
  did = newDid()
  otherDid = newDid()
})
afterEach(() => fs.rmSync(dir, { recursive: true, force: true }))

function onboard(args: string[], card?: Record<string, unknown>, trust = ["--trust", "friend"]) {
  const deps = {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot: dir,
    writeStdout: vi.fn(),
    fetchImpl: vi.fn(async () => ({ ok: true, json: async () => card }) as Response),
  } as unknown as OuroCliDeps
  return runOuroCli(["a2a", "onboard", "--agent", "ada", ...trust, ...args], deps)
}
const fromAddress = (fetchImpl: () => Promise<Response>) =>
  runOuroCli(["a2a", "onboard", "--agent", "ada", "--card-url", "http://127.0.0.1:9/card"], { socketPath: "/tmp/ouro-test.sock", bundlesRoot: dir, writeStdout: vi.fn(), fetchImpl } as unknown as OuroCliDeps)
const byCard = (over: Record<string, unknown> = {}) =>
  onboard(["--card-url", "http://127.0.0.1:19001/.well-known/agent-card.json"], { name: "lovelace", did, url: "http://127.0.0.1:19001", ...over })

describe("ouro a2a onboard for an agent on ouro-v2", () => {
  it("saves the friend and lists it, so ada can answer it", async () => {
    const said = await byCard()
    expect(said).toContain("ada can write to lovelace and answer it. Next: have lovelace add ada too")
    expect(peers()).toEqual([{ did, name: "lovelace", url: "http://127.0.0.1:19001" }])
    expect(friends()).toHaveLength(1)
    // Its address changed.
    await byCard({ url: "https://lovelace.example/a2a" })
    expect(peers()).toEqual([{ did, name: "lovelace", url: "https://lovelace.example/a2a" }])
  })

  it("names the address that gave no card, and why", async () => {
    const refused = Object.assign(new TypeError("fetch failed"), { cause: { code: "ECONNREFUSED" } })
    await expect(fromAddress(async () => { throw refused })).rejects.toThrow("Got no agent card from http://127.0.0.1:9/card: ECONNREFUSED. Nothing was saved.")
    await expect(fromAddress(async () => new Response("no", { status: 404, statusText: "Not Found" }))).rejects.toThrow("(404 Not Found). Nothing was saved.")
    expect(friends()).toEqual([])
  })

  it("keeps the relay and the other agents, however they are written", async () => {
    const other = { peerDid: otherDid, directUrl: "https://other.example" }
    list({ relay: "https://relay.example", peers: [other] })
    const said = await onboard(["--did", did, "--name", "lovelace"])
    expect(said).toContain(`did: ${did}`)
    expect(said).not.toContain("can't answer")
    expect(said).not.toContain("ouro friend update")
    expect(peers()).toEqual({ relay: "https://relay.example", peers: [other, { did, name: "lovelace" }] })
  })

  it("says when there is no way to answer, and keeps an address it knows", async () => {
    expect(await onboard(["--did", did, "--name", "lovelace"])).toContain("lovelace can write to ada, but ada can't answer: no address is known for it.")
    expect(fs.existsSync(peersFile())).toBe(false)
    const other = { did: otherDid, name: "other", url: "https://other.example" }
    list([other, { peer_did: did, direct_url: "https://lovelace.example" }])
    await onboard(["--did", did, "--name", "lovelace"])
    expect(peers()).toEqual([other, { did, name: "lovelace", url: "https://lovelace.example" }])
  })

  it("says a stranger with no way back is turned away", async () => {
    const said = await onboard(["--did", did, "--name", "lovelace"], undefined, [])
    expect(said).toContain("ada turns lovelace's messages away while it is a stranger: run this again with --trust acquaintance")
  })

  it("replaces its own bad entry, and names another agent's", async () => {
    list([{ did, name: "lovelace" }])
    await byCard()
    expect(peers()).toEqual([{ did, name: "lovelace", url: "http://127.0.0.1:19001" }])
    const saved = friends()
    const why = async (entry: unknown, says: string) => {
      list([entry])
      for (const again of [() => byCard(), () => onboard(["--did", did, "--name", "lovelace"])]) {
        await expect(again()).rejects.toMatchObject({ code: "a2a-peer-refused", message: expect.stringContaining(says) })
      }
      expect(peers()).toEqual([entry])
    }
    await why({ did: otherDid, name: "bob" }, "(number 1): bob has no url, and there is no relay")
    await why({ did: otherDid, url: "http://bob.example" }, `(number 1): ${otherDid}, so no agent can be added`)
    await why({ did: otherDid, name: "bob", url: "https://bob.example", trust: "friend" }, "(number 1): bob, so")
    await why({ did: "bob" }, "(number 1), so")
    await why("bob", "(number 1), so")
    list([{ did: otherDid, url: "https://bob.example" }, { did: otherDid, url: "https://bob.example" }])
    await expect(byCard()).rejects.toThrow("(number 2), so")
    expect(friends()).toEqual(saved)
  })

  it.each([
    ["a card with no DID", { did: undefined }, undefined, "names no DID"],
    ["plain http to another machine", { url: "http://lovelace.example" }, undefined, "only over https"],
    ["an address that isn't one", { url: "lovelace" }, undefined, "only over https"],
    ["a peers file that isn't JSON", {}, "{", "can't be read as JSON"],
    ["a peers file with no list", {}, { relay: "https://relay.example" }, "holds no list of peers"],
    ["an empty peers file value", {}, "null", "holds no list of peers"],
  ])("refuses %s and saves nothing", async (_what, card, file, says) => {
    if (file !== undefined) list(file)
    await expect(byCard(card)).rejects.toMatchObject({ code: "a2a-peer-refused", message: expect.stringContaining(says) })
    expect(friends()).toEqual([])
  })
})
