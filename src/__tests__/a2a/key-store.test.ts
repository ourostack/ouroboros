import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { localSecretPlatform, openLocalSecretStore, type LocalSecretDeps, type MachineIdentitySource } from "../../repertoire/local-secret-store"

vi.unmock("../../a2a/key-store")
import { a2aKeySlot, a2aKeySlotAt } from "../../a2a/key-store"

const SEED = "c2VlZC1mb3ItdGVzdHMtb25seS0wMTIzNDU2Nzg5MDE"
const homes: string[] = []
const home = () => { const dir = fs.mkdtempSync(path.join(os.tmpdir(), "a2a-key-store-")); homes.push(dir); return dir }
afterEach(() => { for (const dir of homes.splice(0)) fs.rmSync(dir, { recursive: true, force: true }) })

type Ran = { status: number | null; stdout?: string; stderr?: string; error?: Error }
/** A tool that answers from `reply` and remembers how it was called. */
function tool(reply: (args: string[], input: string | undefined) => Ran) {
  const calls: { command: string; args: string[]; input?: string }[] = []
  const spawnSync = ((command: string, args: string[], options: { input?: string }) => {
    calls.push({ command, args, input: options.input })
    return { stdout: "", stderr: "", ...reply(args, options.input) }
  }) as unknown as LocalSecretDeps["spawnSync"]
  return { calls, spawnSync }
}
const machine = (id: string | null) => (source: MachineIdentitySource) => source === "machine-id" ? id : null

describe("a2aKeySlot", () => {
  it("goes by the platform this runs on", () => {
    expect(localSecretPlatform({})).toBe(process.platform)
  })

  it("keeps the key in the macOS Keychain, off every command line, and never over a key that is there", () => {
    let held: string | null = null
    const { calls, spawnSync } = tool((args, input) => {
      if (args[0] === "find-generic-password") return held === null ? { status: 44, stderr: "The specified item could not be found in the keychain." } : { status: 0, stdout: `${held}\n` }
      if (args[0] === "default-keychain") return { status: 0, stdout: `    "${__filename}"\n` }
      if (held !== null) return { status: 45, stderr: "The specified item already exists in the keychain." }
      held = /"-w" "([^"]+)"/.exec(input!)![1]!
      return { status: 0 }
    })
    const slot = a2aKeySlot("default", { platform: "darwin", spawnSync })
    expect(slot.describe).toBe("macos-keychain (service bot.ouro.a2a, account default)")
    expect(slot.read()).toBeNull()
    slot.add(SEED)
    expect(slot.read()).toBe(SEED)
    expect(() => slot.add("another")).toThrow("failed to store A2A signing key in macOS Keychain: The specified item already exists")
    expect(held).toBe(SEED)
    expect(calls.flatMap((call) => call.args).join(" ")).not.toContain(SEED)
    expect(calls.find((call) => call.args[0] === "-i")!.input).toBe(`add-generic-password "-s" "bot.ouro.a2a" "-a" "default" "-w" "${SEED}"\n`)
  })

  it("quotes what security would otherwise split, and refuses a line break", () => {
    const { calls, spawnSync } = tool(() => ({ status: 0 }))
    a2aKeySlot('/a "b"\\c', { platform: "darwin", spawnSync }).add(SEED)
    expect(calls.find((call) => call.args[0] === "-i")!.input).toContain('"-a" "/a \\"b\\"\\\\c"')
    expect(() => a2aKeySlot("a\nb", { platform: "darwin", spawnSync }).add(SEED)).toThrow("line break")
  })

  it("saves nothing when macOS would ask someone to reset their keychains", () => {
    const gone = path.join(home(), "gone.keychain-db")
    // What macOS 27.3.1 answers with no default keychain, and with one whose file isn't there.
    for (const asked of [{ status: 1, stderr: "security: SecKeychainCopyDefault: A default keychain could not be found." }, { status: 0, stdout: `    "${gone}"\n` }]) {
      const { calls, spawnSync } = tool(() => asked)
      expect(() => a2aKeySlot("default", { platform: "darwin", spawnSync }).add(SEED)).toThrow("failed to store A2A signing key in macOS Keychain: this account has no default keychain. Fix: choose one in Keychain Access, then try again.")
      expect(calls.map((call) => call.args)).toEqual([["default-keychain"]])
    }
  })

  it("still saves when it can't tell whether there is a default keychain", () => {
    // A path below a file fails with ENOTDIR: the look failed, which doesn't show that the keychain is gone.
    for (const asked of [{ status: 51, stderr: "not permitted" }, { status: 0, stdout: `"${path.join(__filename, "x")}"` }]) {
      const { calls, spawnSync } = tool((args) => args[0] === "default-keychain" ? asked : { status: 0 })
      a2aKeySlot("default", { platform: "darwin", spawnSync }).add(SEED)
      expect(calls.map((call) => call.args[0])).toEqual(["default-keychain", "-i"])
    }
  })

  it("doesn't save when asking for the default keychain gets no answer, since saving could offer to reset the keychains", () => {
    const { calls, spawnSync } = tool(() => ({ status: null, error: Object.assign(new Error("spawnSync security ETIMEDOUT"), { code: "ETIMEDOUT" }) }))
    expect(() => a2aKeySlot("default", { platform: "darwin", spawnSync }).add(SEED)).toThrow("failed to store A2A signing key in macOS Keychain: the keychain did not respond")
    expect(calls.map((call) => call.args)).toEqual([["default-keychain"]])
  })

  it("says why a keychain did not answer instead of saying it has no key", () => {
    for (const [ran, says] of [[{ status: 36, stderr: "User interaction is not allowed." }, "User interaction is not allowed."], [{ status: 50 }, "exit 50"], [{ status: null }, "the tool was stopped"], [{ status: null, error: new Error("spawn ENOENT") }, "spawn ENOENT"]] as [Ran, string][]) {
      expect(() => a2aKeySlot("default", { platform: "darwin", spawnSync: tool(() => ran).spawnSync }).read()).toThrow(`failed to read A2A signing key from macOS Keychain: ${says}`)
    }
  })

  it("bounds macOS reads and treats a timeout as a failure even if the tool also reports a missing item", () => {
    const spawnSync = vi.fn(() => ({
      status: 44, stdout: "", stderr: "The specified item could not be found in the keychain.",
      error: Object.assign(new Error("spawnSync security ETIMEDOUT"), { code: "ETIMEDOUT" }),
    }))
    const slot = a2aKeySlot("default", { platform: "darwin", spawnSync: spawnSync as LocalSecretDeps["spawnSync"] })
    expect(() => slot.read()).toThrow("the keychain did not respond; it may be locked")
    expect(spawnSync).toHaveBeenCalledWith("security", ["find-generic-password", "-s", "bot.ouro.a2a", "-a", "default", "-w"], { encoding: "utf8", timeout: 30_000, killSignal: "SIGKILL" })
    // With a copy, a keychain that can't even say whether it is locked isn't read, since that could open the dialog.
    spawnSync.mockClear()
    expect(() => slot.read({ haveCopy: true })).toThrow("the keychain did not respond; it may be locked")
    expect(spawnSync.mock.calls).toEqual([["osascript", expect.any(Array), { encoding: "utf8", timeout: 5000, killSignal: "SIGKILL" }]])
  })

  it("bounds a macOS save, and waits long only once until the keychain answers again", () => {
    let answers = true
    let missing = false
    const waits: unknown[] = []
    const spawnSync = ((_command: string, args: string[], options: { timeout?: number }) => {
      if (args[0] === "-l") return { status: 0, stdout: "open", stderr: "" }
      waits.push([args[0], options.timeout])
      if (missing) return { status: 44, stdout: "", stderr: "" }
      if (args[0] === "default-keychain" || answers) return { status: 0, stdout: "", stderr: "" }
      return { status: null, stdout: "", stderr: "", error: Object.assign(new Error("spawnSync security ETIMEDOUT"), { code: "ETIMEDOUT" }) }
    }) as unknown as LocalSecretDeps["spawnSync"]
    const slot = a2aKeySlot("default", { platform: "darwin", spawnSync })
    slot.read()
    waits.length = 0
    answers = false
    expect(() => slot.add(SEED)).toThrow("failed to store A2A signing key in macOS Keychain: the keychain did not respond; it may be locked")
    expect(() => slot.read()).toThrow("the keychain did not respond")
    expect(() => slot.add(SEED)).toThrow("the keychain did not respond")
    // A locked keychain still says that another item isn't there.
    missing = true
    expect(slot.read()).toBeNull()
    missing = false
    expect(() => slot.read()).toThrow("the keychain did not respond")
    answers = true
    slot.read()
    slot.read()
    slot.add(SEED, { haveCopy: true })
    expect(waits).toEqual([
      ["default-keychain", 5_000], ["-i", 30_000],
      ["find-generic-password", 5_000],
      ["default-keychain", 5_000], ["-i", 5_000],
      ["find-generic-password", 5_000], ["find-generic-password", 5_000],
      ["find-generic-password", 5_000], ["find-generic-password", 30_000],
      ["default-keychain", 5_000], ["-i", 5_000],
    ])
  })

  it.each([
    ["unknown status", { status: 0, stdout: "unknown" }],
    ["empty status", { status: 0 }],
    ["failed probe", { status: 1, stderr: "Security framework unavailable" }],
    ["failed probe with misleading output", { status: 1, stdout: "open" }],
    ["missing probe", { status: null, error: new Error("spawn osascript ENOENT") }],
  ] as [string, Ran][])("does not ask for a password with a usable copy and %s", (_how, reply) => {
    const { calls, spawnSync } = tool((args) => args[0] === "default-keychain" ? { status: 0 } : reply)
    const slot = a2aKeySlot("default", { platform: "darwin", spawnSync })
    expect(() => slot.read({ haveCopy: true })).toThrow("the keychain's lock status could not be checked")
    expect(() => slot.add(SEED, { haveCopy: true })).toThrow("the keychain's lock status could not be checked")
    expect(calls.map(({ command, args }) => [command, args[0]])).toEqual([
      ["osascript", "-l"], ["security", "default-keychain"], ["osascript", "-l"],
    ])
  })

  it("uses a confirmed open keychain with a copy and the short operation budget", () => {
    const spawnSync = vi.fn((command: string) => ({
      status: 0, stdout: command === "osascript" ? "open" : SEED, stderr: "",
    }))
    const slot = a2aKeySlot("default", { platform: "darwin", spawnSync: spawnSync as LocalSecretDeps["spawnSync"] })
    expect(slot.read({ haveCopy: true })).toBe(SEED)
    expect(spawnSync.mock.calls.map(([command]) => command)).toEqual(["osascript", "security"])
    expect(spawnSync).toHaveBeenLastCalledWith("security", expect.any(Array), { encoding: "utf8", timeout: 5000, killSignal: "SIGKILL" })
  })

  it.each([
    ["nobody answers", { status: null, error: Object.assign(new Error("spawnSync security ETIMEDOUT"), { code: "ETIMEDOUT" }) }, "did not respond"],
    ["somebody presses Cancel", { status: 128, stderr: "security: SecKeychainItemCopyContent: User canceled the operation." }, "somebody pressed Cancel or Deny when macOS asked about the keychain: security: SecKeychainItemCopyContent: User canceled the operation. Blocked by the person at this Mac. Fix: if the login keychain is locked, unlock it"],
    ["macOS cancels without a reason", { status: 128 }, "somebody pressed Cancel or Deny when macOS asked about the keychain: exit 128. Blocked by the person at this Mac"],
    ["macOS refuses without a reason", { status: 51 }, "macOS refused access to the keychain: exit 51. Blocked by macOS"],
    ["somebody types the wrong password", { status: 51, stderr: "security: SecKeychainItemCopyContent: The user name or passphrase you entered is not correct." }, "macOS refused access to the keychain: security: SecKeychainItemCopyContent: The user name or passphrase you entered is not correct. Blocked by macOS: the password was wrong, or this item doesn't allow it. Fix: if the login keychain is locked, unlock it"],
  ] as [string, Ran, string][])("doesn't ask anyone to unlock a keychain when there is a copy, and asks only once when there is none and %s", (_how, unanswered, says) => {
    let locked = true
    const { calls, spawnSync } = tool((args) => {
      if (args[0] === "-l") return { status: 0, stdout: locked ? "locked\n" : "open\n" }
      if (args[0] === "default-keychain" || !locked) return { status: 0, stdout: args[0] === "find-generic-password" ? SEED : "" }
      return unanswered
    })
    const ran = (work: () => unknown) => {
      calls.length = 0
      let said: unknown
      try { said = work() } catch (error) { said = error }
      return { said, asked: calls.some(({ args }) => args[0] === "find-generic-password" || args[0] === "-i") }
    }
    const refused = { asked: false, said: expect.objectContaining({ code: "keychain-refused", message: expect.stringContaining("macOS Keychain: the keychain is locked. Blocked by macOS: it needs its password first. Fix: unlock it in Keychain Access, then try again.") as string }) as unknown }
    const slot = a2aKeySlot("default", { platform: "darwin", spawnSync })
    expect(ran(() => slot.read({ haveCopy: true }))).toEqual(refused)
    expect(ran(() => slot.add(SEED, { haveCopy: true }))).toEqual(refused)
    // Nothing else has the key, so somebody gets the chance to unlock it, once.
    expect(ran(() => slot.read())).toMatchObject({ asked: true, said: { code: "keychain-refused", message: expect.stringContaining(says) as string } })
    expect(ran(() => slot.read())).toEqual(refused)
    expect(ran(() => slot.add(SEED))).toEqual(refused)
    locked = false
    expect(ran(() => slot.read({ haveCopy: true }))).toEqual({ asked: true, said: SEED })
  })

  it.each(["read", "save", "remove"] as const)("keeps macOS's cancellation reason during a %s", (operation) => {
    let canceled = false
    const reason = "security: SecKeychainItemCopyContent: User canceled the operation."
    const { spawnSync } = tool((args) => {
      if (args[0] === "-l") return { status: 0, stdout: "open" }
      if (args[0] === "default-keychain" || !canceled) return { status: 0, stdout: SEED }
      return { status: 128, stderr: reason }
    })
    const deps = { platform: "darwin" as const, spawnSync }
    const slot = a2aKeySlot("default", deps)
    slot.read()
    canceled = true
    const work = operation === "read" ? () => slot.read()
      : operation === "save" ? () => slot.add(SEED)
        : () => openLocalSecretStore("macos-keychain", deps).remove({
          service: "bot.ouro.a2a", account: "default", id: "cancel-test", noun: "A2A signing key",
          label: "Disposable cancellation test", resealFix: "", noIdentityFix: "",
        })
    expect(work).toThrow(reason)
    expect(work).toThrow("Blocked by the person at this Mac")
    canceled = false
    slot.read()
  })

  it("uses a Linux Secret Service that answers, with the key on standard input", () => {
    const { calls, spawnSync } = tool((args) => args[0] === "lookup" ? { status: 1 } : { status: 0 })
    const slot = a2aKeySlot("default", { platform: "linux", spawnSync })
    expect(slot.describe).toBe("secret-service (service bot.ouro.a2a, account default)")
    slot.add(SEED)
    expect(calls.at(-1)).toEqual({ command: "secret-tool", args: ["store", "--label", "Ouroboros A2A identity (default)", "service", "bot.ouro.a2a", "account", "default"], input: SEED })
  })

  it("seals the key to the machine when the Secret Service is missing or does not answer, and never writes it in plaintext", () => {
    const missing = tool(() => ({ status: null, error: Object.assign(new Error("spawn secret-tool ENOENT"), { code: "ENOENT" }) }))
    const broken = tool((args) => args[0] === "--version" ? { status: 0 } : { status: 1, stderr: "Cannot autolaunch D-Bus without X11 $DISPLAY" })
    for (const { spawnSync } of [missing, broken]) {
      const homeDir = home()
      const slot = a2aKeySlot("default", { platform: "linux", spawnSync, homeDir, readMachineIdentity: machine("machine-a") })
      expect(slot.kind).toBe("sealed-file")
      expect(slot.read()).toBeNull()
      slot.add(SEED)
      expect(slot.read()).toBe(SEED)
      const dir = path.join(homeDir, ".ouro-cli", "vault-unlock-sealed")
      const [file] = fs.readdirSync(dir)
      expect(fs.readFileSync(path.join(dir, file!), "utf8")).not.toContain(SEED)
      expect(() => a2aKeySlot("default", { platform: "linux", spawnSync, homeDir, readMachineIdentity: machine("machine-b") }).read()).toThrow(/A2A signing key.*another machine.*run this on the machine that made the key/)
    }
  })

  it("says what to install on a machine with nowhere to keep a key, and leaves nothing behind", () => {
    const { spawnSync } = tool(() => ({ status: null, error: Object.assign(new Error("ENOENT"), { code: "ENOENT" }) }))
    const homeDir = home()
    expect(() => a2aKeySlot("default", { platform: "linux", spawnSync, homeDir, readMachineIdentity: machine(null) }).add(SEED)).toThrow("install a Secret Service")
    expect(fs.readdirSync(homeDir)).toEqual([])
  })

  it("protects the key with DPAPI on Windows", () => {
    const { spawnSync } = tool((_args, input) => {
      const payload = JSON.parse(input!) as { mode: string; secret?: string; ciphertext?: string }
      return { status: 0, stdout: payload.mode === "protect" ? Buffer.from(payload.secret!).toString("base64") : payload.ciphertext! }
    })
    const slot = a2aKeySlot("default", { platform: "win32", spawnSync, homeDir: home() })
    expect(slot.kind).toBe("windows-dpapi")
    slot.add(SEED)
    expect(slot.read()).toBe(SEED)
  })
})

describe("the spare copy", () => {
  it("is sealed to this machine beside a keychain, readable when the keychain is empty, and never plaintext", () => {
    const { spawnSync } = tool(() => ({ status: 44 }))
    const homeDir = home()
    const deps = { platform: "darwin" as const, spawnSync, homeDir, readMachineIdentity: () => "mac-a" }
    const spare = a2aKeySlot("default", deps).spare!("did:key:zOne")
    expect(spare.describe).toBe("sealed-file (service bot.ouro.a2a, account default, did:key:zOne)")
    expect(spare.read()).toBeNull()
    spare.write(SEED)
    expect(a2aKeySlot("default", deps).spare!("did:key:zOne").read()).toBe(SEED)
    expect(a2aKeySlot("default", deps).spare!("did:key:zTwo").read()).toBeNull()
    const dir = path.join(homeDir, ".ouro-cli", "vault-unlock-sealed")
    const [file] = fs.readdirSync(dir)
    expect(fs.readFileSync(path.join(dir, file!), "utf8")).not.toContain(SEED)
    expect(fs.statSync(path.join(dir, file!)).mode & 0o777).toBe(0o600)
  })
})

describe("a tool this machine doesn't have", () => {
  it.skipIf(process.platform === "win32")("fails the write and leaves nothing behind", () => {
    const homeDir = home()
    expect(() => a2aKeySlot("default", { platform: "win32", homeDir }).add(SEED)).toThrow(/Windows DPAPI protect failed: .*ENOENT/)
    expect(fs.readdirSync(homeDir)).toEqual([])
  })
})

describe("a2aKeySlotAt", () => {
  it("opens the exact slot a moved file names, whichever tool moved it", () => {
    const { calls, spawnSync } = tool(() => ({ status: 0, stdout: SEED }))
    expect(a2aKeySlotAt("macos-keychain (service my.service, account /a b/client.json)", { spawnSync })!.read()).toBe(SEED)
    expect(calls[0]!.args).toEqual(["find-generic-password", "-s", "my.service", "-a", "/a b/client.json", "-w"])
    expect(a2aKeySlotAt("secret-service (service bot.ouro.a2a, account default)")!.kind).toBe("linux-secret-service")
  })

  it("returns null for a store v1 can't read", () => {
    expect(a2aKeySlotAt("plaintext-file (/keys/default.json)")).toBeNull()
    expect(a2aKeySlotAt("hsm (service a, account b)")).toBeNull()
  })
})
