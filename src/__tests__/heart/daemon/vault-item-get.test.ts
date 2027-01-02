import * as fs from "node:fs"
import { createHash } from "node:crypto"
import { spawn } from "node:child_process"
import { once } from "node:events"
import { Socket } from "node:net"
import * as os from "node:os"
import * as path from "node:path"
import { Writable } from "node:stream"
import { FileFriendStore } from "@ouro.bot/friends"
import { parse } from "shell-quote"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { stdoutPipeWriter } from "../../../heart/daemon/cli-defaults"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { registerGlobalLogSink } from "../../../nerves"
import { getCredentialStore } from "../../../repertoire/credential-access"

vi.mock("@ouro.bot/friends", async original => ({
  ...await original<typeof import("@ouro.bot/friends")>(),
  machineOwnerUsername: () => login,
}))

const items = new Map<string, string>()
const read = vi.fn(async (item: string) => items.get(item))
vi.mock("../../../repertoire/credential-access", () => ({
  getCredentialStore: vi.fn((agent: string) => {
    if (agent !== "fixture") throw new Error("unexpected store")
    return {
      store: async (item: string, data: { password: string }) => { items.set(item, data.password) },
      get: async (item: string) => items.has(item) ? { domain: item } : null,
      getRawSecret: (item: string, field: string) => {
        if (field !== "password") throw new Error("unexpected field")
        return read(item)
      },
    }
  }),
}))

const item = "examples/reader's sample|1"
const value = "harmless\nsample \u2603"
const args = ["--agent", "fixture", "--item", item]
const get = ["vault", "item", "get", ...args]
const output = vi.fn()
const pipe = vi.fn(async (_text: string) => {})
let login = "fixture-owner"
let uid: number | undefined
let root: string
let deps: OuroCliDeps

function linkOwner(trustLevel: string, admissionState?: string) {
  const friends = path.join(root, "fixture.ouro", "friends")
  fs.mkdirSync(friends, { recursive: true })
  fs.writeFileSync(path.join(root, "fixture.ouro", "agent.json"), "{}")
  fs.writeFileSync(path.join(friends, "owner.json"), JSON.stringify({
    id: "owner", name: "Fixture owner", trustLevel, admissionState,
    externalIds: [{ provider: "local", externalId: "fixture-owner", linkedAt: "2026-12-27" }],
  }))
}

beforeEach(() => {
  login = "fixture-owner"
  root = fs.mkdtempSync(path.join(os.tmpdir(), "vault-item-get-"))
  linkOwner("family")
  // A login that doesn't own the bundle, unless a test says it does.
  uid = fs.statSync(root).uid + 1
  vi.spyOn(process, "getuid").mockImplementation(() => uid as number)
  deps = {
    bundlesRoot: root, homeDir: root, socketPath: path.join(root, "unused"),
    sendCommand: vi.fn(), startDaemonProcess: vi.fn(), checkSocketAlive: vi.fn(),
    cleanupStaleSocket: vi.fn(), fallbackPendingMessage: vi.fn(),
    isTTY: false, writeStdout: output, writeStderr: output, writeRaw: output, writePipe: pipe,
    promptSecret: async () => value,
  }
})

afterEach(() => {
  items.clear()
  vi.mocked(process.getuid!).mockRestore()
  vi.clearAllMocks()
  fs.rmSync(root, { recursive: true, force: true })
})

describe("ouro vault item get", () => {
  it("pipes a plain password unchanged, including JSON scalar text", async ({ onTestFinished }) => {
    const events: string[] = []
    onTestFinished(registerGlobalLogSink(entry => { events.push(JSON.stringify(entry)) }))
    for (const raw of [value, "null", '"quoted"', "42", "  "]) {
      items.set(item, raw)
      const digest = createHash("sha256").update(raw).digest("hex")
      for (const flags of [[], ["--secret-field", "password"]]) {
        let actual = ""
        await runOuroCli([...get, ...flags], { ...deps, writePipe: async text => { actual = createHash("sha256").update(text).digest("hex") } })
        expect(actual === digest).toBe(true)
      }
      await expect(runOuroCli([...get, "--secret-field", "other"], deps)).rejects.toMatchObject({ code: "vault-item-field" })
    }
    expect(JSON.stringify(output.mock.calls).includes(value)).toBe(false)
    expect(events.some(event => event.includes(value))).toBe(false)
  })

  it("follows status into a real pipe for a plain password", async () => {
    items.set(item, value)
    const status = await runOuroCli(["vault", "item", "status", ...args], deps)
    expect(read).not.toHaveBeenCalled()
    expect(status).toContain("For a supported item")
    const line = status.split("\n").find(line => line.includes("ouro vault item get"))!
    const words = parse(line.slice(line.indexOf("ouro "), line.indexOf(" | ")))
    const gate = gateCommandArgs(words.slice(1).map(String))
    if (gate.kind !== "pass") throw new Error("status suggested an unusable command")
    const receiver = spawn(process.execPath, ["-e", "const h = require('node:crypto').createHash('sha256'); process.stdin.on('data', chunk => h.update(chunk)); process.stdin.on('end', () => process.stdout.write(h.digest('hex')))"])
    let digest = ""
    receiver.stdout.setEncoding("utf8")
    receiver.stdout.on("data", chunk => { digest += chunk })
    const finished = once(receiver, "close")
    await runOuroCli(gate.args, { ...deps, writePipe: stdoutPipeWriter(receiver.stdin) })
    receiver.stdin.end()
    const [exitCode] = await finished
    expect(exitCode).toBe(0)
    expect(digest === createHash("sha256").update(value).digest("hex")).toBe(true)
    expect(JSON.stringify(output.mock.calls).includes(value)).toBe(false)
  })

  it("pipes the saved value when untrusted records also match the owner", async () => {
    await runOuroCli(["vault", "item", "set", ...args, "--secret-field", "sample"], deps)
    const friends = path.join(root, "fixture.ouro", "friends")
    for (const [id, externalId] of [["stray-one", "fixture-owner@host-one"], ["stray-two", "fixture-owner@host-two"]]) {
      fs.writeFileSync(path.join(friends, `${id}.json`), JSON.stringify({
        id, name: id, trustLevel: "stranger",
        externalIds: [{ provider: "local", externalId, linkedAt: "2026-12-27" }],
      }))
    }
    let hash = ""
    await runOuroCli(get, { ...deps, writePipe: async text => { hash = createHash("sha256").update(text).digest("hex") } })
    expect(hash).toBe(createHash("sha256").update(value).digest("hex"))
    fs.unlinkSync(path.join(friends, "owner.json"))
    await expect(runOuroCli(get, deps)).rejects.toMatchObject({ code: "vault-item-denied" })
  })

  it("refuses a login that is neither the agent's nor the owner's", async () => {
    await runOuroCli(["vault", "item", "set", ...args, "--secret-field", "sample"], deps)
    login = "unrelated-login"
    await expect(runOuroCli(get, deps)).rejects.toMatchObject({
      code: "vault-item-denied", message: expect.stringMatching(/local.*family|family.*local/i),
    })
    expect(pipe).not.toHaveBeenCalled()
    expect(JSON.stringify(output.mock.calls).includes(value)).toBe(false)
  })

  it("pipes to the agent's own login, whatever it is called, and to no other that isn't linked", async () => {
    await runOuroCli(["vault", "item", "set", ...args, "--secret-field", "sample"], deps)
    login = "fixture-agent-login"
    const own = fs.statSync(root).uid
    const denied = (why: RegExp) => expect(runOuroCli(get, deps)).rejects.toMatchObject({ code: "vault-item-denied", message: expect.stringMatching(why) })
    await denied(/isn't the agent's own login/)
    uid = undefined
    await denied(/isn't the agent's own login/)
    uid = own
    await runOuroCli(get, deps)
    expect(pipe.mock.calls.length === 1 && pipe.mock.calls[0][0] === value).toBe(true)
    const friends = path.join(root, "fixture.ouro", "friends")
    for (const kind of ["human", "agent"]) {
      fs.writeFileSync(path.join(friends, "revoked.json"), JSON.stringify({
        id: "revoked", name: "revoked", kind, trustLevel: "family", admissionState: "revoked",
        externalIds: [{ provider: "local", externalId: "fixture-agent-login@host", linkedAt: "2026-12-27" }],
      }))
      await denied(/aren't an active family person's/)
    }
    fs.unlinkSync(path.join(friends, "revoked.json"))
    linkOwner("family", "revoked")
    await denied(/no active family record/)
    expect(pipe).toHaveBeenCalledOnce()
  })

  it("follows status after a save and pipes only the exact UTF-8 bytes, without a second copy", async ({ onTestFinished }) => {
    const events: string[] = []
    onTestFinished(registerGlobalLogSink(entry => { events.push(JSON.stringify(entry)) }))
    await runOuroCli(["vault", "item", "set", ...args, "--secret-field", "sample", "--note", "not for the pipe"], deps)
    const status = await runOuroCli(["vault", "item", "status", ...args], deps)
    expect(read).not.toHaveBeenCalled()
    expect(status.includes(value)).toBe(false)
    expect(status).toContain("ouro vault item get")
    const line = status.split("\n").find(line => line.includes("ouro vault item get"))!
    const words = parse(line.slice(line.indexOf("ouro "), line.indexOf(" | ")))
    expect(words).toEqual(["ouro", ...get])
    const gate = gateCommandArgs(words.slice(1).map(String))
    if (gate.kind !== "pass") throw new Error("status suggested an unusable command")
    output.mockClear()
    const stdout = new Socket()
    onTestFinished(() => { stdout.destroy() })
    const chunks: Buffer[] = []
    vi.spyOn(stdout, "_write").mockImplementation((chunk, _encoding, callback) => {
      chunks.push(Buffer.from(chunk))
      callback()
    })
    expect(await runOuroCli(gate.args, { ...deps, writePipe: stdoutPipeWriter(stdout) })).toBe("")
    expect(Buffer.concat(chunks).equals(Buffer.from(value))).toBe(true)
    expect(stdout.listenerCount("error")).toBe(0)
    expect(output).not.toHaveBeenCalled()
    expect(events.some(event => event.includes("harmless"))).toBe(false)
  })

  it("refuses a terminal or ordinary file before opening the vault and shows a pipeline", async () => {
    const terminal = Object.assign(new Socket(), { isTTY: true })
    for (const target of [{ isTTY: true }, { writePipe: stdoutPipeWriter(terminal) }, { writePipe: stdoutPipeWriter(new Writable()) }]) {
      await expect(runOuroCli([...get, "--secret-field", "sample"], { ...deps, ...target })).rejects.toMatchObject({
        code: "private-protocol-required", message: expect.stringMatching(/ouro vault item get .* --secret-field sample \| /),
      })
    }
    terminal.destroy()
    expect(getCredentialStore).not.toHaveBeenCalled()
    expect(pipe).not.toHaveBeenCalled()
    expect(output).not.toHaveBeenCalled()
  })

  it("denies an unlinked, non-family, revoked or mismatched caller before looking for the item", async () => {
    const denied = { code: "vault-item-denied" }
    await expect(runOuroCli(get, { ...deps, whoamiInfo: () => ({ agentName: "not-fixture", homePath: root, bonesVersion: "test" }) })).rejects.toMatchObject(denied)
    const lookup = vi.spyOn(FileFriendStore.prototype, "listAll").mockRejectedValueOnce(new Error(value))
    const refusal = await runOuroCli(get, deps).catch(error => error)
    expect(refusal.code).toBe(denied.code)
    expect(refusal.message.includes(value)).toBe(false)
    lookup.mockRestore()
    linkOwner("friend")
    await expect(runOuroCli(get, deps)).rejects.toMatchObject(denied)
    linkOwner("family", "revoked")
    await expect(runOuroCli(get, deps)).rejects.toMatchObject(denied)
    linkOwner("family")
    fs.copyFileSync(path.join(root, "fixture.ouro", "friends", "owner.json"), path.join(root, "fixture.ouro", "friends", "duplicate.json"))
    await expect(runOuroCli(get, deps)).rejects.toMatchObject({ ...denied, message: expect.stringContaining("2 active family records") })
    fs.unlinkSync(path.join(root, "fixture.ouro", "friends", "duplicate.json"))
    fs.unlinkSync(path.join(root, "fixture.ouro", "friends", "owner.json"))
    await expect(runOuroCli(get, deps)).rejects.toMatchObject(denied)
    expect(getCredentialStore).not.toHaveBeenCalled()
    expect(pipe).not.toHaveBeenCalled()
    expect(output).not.toHaveBeenCalled()
  })

  it("does not create a missing bundle or follow a bundle alias for authorization", async () => {
    const bundle = path.join(root, "fixture.ouro")
    const moved = path.join(root, "moved")
    fs.renameSync(bundle, moved)
    await expect(runOuroCli(get, deps)).rejects.toMatchObject({ code: "vault-item-denied" })
    expect(fs.existsSync(bundle)).toBe(false)
    fs.symlinkSync(moved, bundle, "junction")
    await expect(runOuroCli(get, deps)).rejects.toMatchObject({ code: "vault-item-denied" })
    expect(getCredentialStore).not.toHaveBeenCalled()
  })

  it("refuses managed paths, ambiguous arguments and unsafe agent names before any store access", async () => {
    expect(parseOuroCommand(["vault", "item", "get", "--agent", "Sample Agent", "--item", item])).toMatchObject({ agent: "Sample Agent", item })
    for (const name of ["providers/example", "runtime/config", "runtime/machines/test/config", "runtime/copies-key", "runtime/a2a-keys/example", "user-profile/example", "ops/bitwarden/fixture"]) {
      await expect(runOuroCli([...get.slice(0, -1), name], deps)).rejects.toMatchObject({ code: "vault-item-denied" })
    }
    for (const invalid of [
      ["--item", item], ["--agent", "../fixture", "--item", item], ["--agent", "fixture"],
      [...args, "--prefix", "examples"], [...args, "--item", item], [...args, "--secret-field", "a", "--secret-field", "b"],
    ]) {
      await expect(runOuroCli(["vault", "item", "get", ...invalid], deps)).rejects.toMatchObject({ code: "usage" })
    }
    await expect(runOuroCli(["vault", "item", "get", "--agent", "SerpentGuide", "--item", item], deps)).rejects.toMatchObject({ code: "vault-item-denied" })
    expect(getCredentialStore).not.toHaveBeenCalled()
    expect(pipe).not.toHaveBeenCalled()
  })

  it("keeps missing, invalid, locked and failed output cases free of values and backend diagnostics", async () => {
    expect(await runOuroCli(["vault", "item", "status", ...args], deps)).not.toContain("vault item get")
    await expect(runOuroCli(get, deps)).rejects.toMatchObject({ code: "vault-item-missing" })
    expect(read).not.toHaveBeenCalled()
    for (const raw of [JSON.stringify({ schemaVersion: 2, sample: value }), "[]", '{"schemaVersion":1,"secretFields":[]}', '{"schemaVersion":1,"secretFields":{"x":false}}', '{"schemaVersion":1,"secretFields":{"x":" "}}']) {
      items.set(item, raw)
      const error = await runOuroCli(get, deps).catch(error => error)
      expect(error.code).toBe("vault-item-format")
      expect(error.message.includes(raw)).toBe(false)
    }
    read.mockRejectedValueOnce(new Error(value))
    const readError = await runOuroCli(get, deps).catch(error => error)
    expect(readError.code).toBe("vault-read-failed")
    expect(readError.message.includes(value)).toBe(false)
    expect(pipe).not.toHaveBeenCalled()
    items.set(item, JSON.stringify({ schemaVersion: 1, secretFields: { sample: value } }))
    const closed = new Socket().destroy()
    const pipeError = await runOuroCli(get, { ...deps, writePipe: stdoutPipeWriter(closed) }).catch(error => error)
    expect(pipeError.code).toBe("vault-pipe-failed")
    expect(pipeError.message.includes(value)).toBe(false)
    expect(JSON.stringify(output.mock.calls)).not.toContain("harmless")
  })

  it("keeps status metadata-only and does not suggest readback for a managed path", async () => {
    items.set("runtime/config", "not an ordinary item")
    const status = await runOuroCli(["vault", "item", "status", "--agent", "fixture", "--item", "runtime/config"], deps)
    expect(status).toContain("status: present")
    expect(status).not.toContain("vault item get")
    expect(read).not.toHaveBeenCalled()
  })

  it("requires one exact secret field when several are saved and never selects a public or inherited field", async () => {
    items.set(item, JSON.stringify({ schemaVersion: 1, publicFields: { label: "public" }, secretFields: { first: "other", second: ` ${value}\n` } }))
    for (const flags of [[], ["--secret-field", "label"], ["--secret-field", "constructor"]]) {
      await expect(runOuroCli([...get, ...flags], deps)).rejects.toMatchObject({
        code: "vault-item-field", message: expect.stringContaining("--secret-field"),
      })
    }
    expect(pipe).not.toHaveBeenCalled()
    await runOuroCli([...get, "--secret-field", "second"], deps)
    expect(pipe.mock.calls.length === 1 && pipe.mock.calls[0][0] === ` ${value}\n`).toBe(true)
    expect(output).not.toHaveBeenCalled()
  })
})
