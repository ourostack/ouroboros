import * as crypto from "node:crypto"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const mockEmitNervesEvent = vi.fn()
vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: (...args: unknown[]) => mockEmitNervesEvent(...args),
}))

import {
  bitwardenAppDataDir,
  clearVaultUnlockRejection,
  clearVaultUnlockSecret,
  credentialVaultNotConfiguredError,
  getVaultUnlockStatus,
  isCredentialVaultNotConfiguredError,
  noteVaultUnlockSelfHeal,
  promptConfirmedVaultUnlockSecret,
  readVaultUnlockRejection,
  readVaultUnlockSecret,
  recordVaultUnlockRejection,
  resolveVaultUnlockStore,
  storeVaultUnlockSecret,
  vaultCreateRecoverFix,
  vaultUnlockReplaceRecoverFix,
  type VaultUnlockConfig,
  type VaultUnlockDeps,
} from "../../repertoire/vault-unlock"

const config: VaultUnlockConfig = {
  agentName: "slugger",
  email: "operator@example.com",
  serverUrl: "https://vault.example.com",
}

const createdDirs: string[] = []
let originalLocalAppData: string | undefined

function emitTestEvent(testName: string): void {
  mockEmitNervesEvent({
    component: "test",
    event: "test.case",
    message: testName,
    meta: {},
  })
}

function tempHome(prefix = "ouro-vault-unlock-"): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  createdDirs.push(dir)
  return dir
}

function vaultDigest(serverUrl: string, email: string): string {
  return crypto.createHash("sha256").update(`${serverUrl}:${email}`).digest("hex").slice(0, 24)
}

function legacyPlaintextPath(homeDir: string, serverUrl: string, email: string): string {
  return path.join(homeDir, ".ouro-cli", "vault-unlock", `${vaultDigest(serverUrl, email)}.secret`)
}

function legacyWindowsDpapiPath(homeDir: string, serverUrl: string, email: string): string {
  return path.join(homeDir, ".ouro-cli", "vault-unlock-dpapi", "vault-unlock", `${vaultDigest(serverUrl, email)}.dpapi`)
}

function ok(stdout = ""): ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>> {
  return { status: 0, stdout, stderr: "" } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
}

function fail(stderr = "nope", message?: string): ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>> {
  return {
    status: 1,
    stdout: "",
    stderr,
    ...(message ? { error: new Error(message) } : {}),
  } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
}

/** macOS Keychain's own answer for an item it doesn't have. */
function noKeychainItem(): ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>> {
  return { status: 44, stdout: "", stderr: "" } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
}

function failWithNonStringStderr(): ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>> {
  return {
    status: 1,
    stdout: "",
    stderr: Buffer.from(""),
  } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
}

function missingCommand(): ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>> {
  const error = Object.assign(new Error("missing command"), { code: "ENOENT" })
  return { status: null, stdout: "", stderr: "", error } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
}

describe("vault unlock local stores", () => {
  beforeEach(() => {
    originalLocalAppData = process.env.LOCALAPPDATA
    vi.clearAllMocks()
  })

  afterEach(() => {
    if (originalLocalAppData === undefined) {
      delete process.env.LOCALAPPDATA
    } else {
      process.env.LOCALAPPDATA = originalLocalAppData
    }
    for (const dir of createdDirs.splice(0)) {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it("confirms new vault unlock secrets before returning them", async () => {
    emitTestEvent("vault unlock confirmed prompt")
    const prompts: string[] = []
    const secret = await promptConfirmedVaultUnlockSecret({
      promptSecret: async (question) => {
        prompts.push(question)
        return "Strong-secret1!"
      },
      question: "Choose secret: ",
      confirmQuestion: "Confirm secret: ",
      emptyError: "empty secret",
    })

    expect(secret).toBe("Strong-secret1!")
    expect(prompts).toEqual(["Choose secret: ", "Confirm secret: "])
  })

  it("rejects weak or mismatched new vault unlock secrets with actionable errors", async () => {
    emitTestEvent("vault unlock confirmed prompt guards")
    const weakPrompt = vi.fn(async () => "weak")
    await expect(promptConfirmedVaultUnlockSecret({
      promptSecret: weakPrompt,
      question: "Choose secret: ",
      confirmQuestion: "Confirm secret: ",
      emptyError: "empty secret",
    })).rejects.toThrow("add at least 8 characters, an uppercase letter, a number, a special character")
    expect(weakPrompt).toHaveBeenCalledTimes(1)

    await expect(promptConfirmedVaultUnlockSecret({
      promptSecret: async () => "PASSWORD1!",
      question: "Choose secret: ",
      confirmQuestion: "Confirm secret: ",
      emptyError: "empty secret",
    })).rejects.toThrow("add a lowercase letter")

    const mismatchAnswers = ["Strong-secret1!", "Other-secret1!"]
    await expect(promptConfirmedVaultUnlockSecret({
      promptSecret: async () => mismatchAnswers.shift() ?? "",
      question: "Choose secret: ",
      confirmQuestion: "Confirm secret: ",
      emptyError: "empty secret",
    })).rejects.toThrow("vault unlock secrets did not match")

    await expect(promptConfirmedVaultUnlockSecret({
      promptSecret: async () => "   ",
      question: "Choose secret: ",
      confirmQuestion: "Confirm secret: ",
      emptyError: "empty secret",
    })).rejects.toThrow("empty secret")
  })

  it("selects platform secure stores and explicit plaintext fallback", () => {
    emitTestEvent("vault unlock store selection")

    expect(resolveVaultUnlockStore(config, { platform: "darwin" })).toMatchObject({
      kind: "macos-keychain",
      secure: true,
      location: "macOS Keychain",
    })
    expect(resolveVaultUnlockStore(config, { platform: "darwin", store: "macos-keychain" })).toMatchObject({
      kind: "macos-keychain",
      secure: true,
      location: "macOS Keychain",
    })

    process.env.LOCALAPPDATA = tempHome("ouro-localappdata-")
    const windowsStore = resolveVaultUnlockStore(config, { platform: "win32", homeDir: "/unused" })
    expect(windowsStore.kind).toBe("windows-dpapi")
    expect(windowsStore.location).toContain(path.join(process.env.LOCALAPPDATA, "Ouro", "vault-unlock"))
    expect(resolveVaultUnlockStore(config, { platform: "win32", homeDir: "/unused", store: "windows-dpapi" })).toMatchObject({
      kind: "windows-dpapi",
      secure: true,
    })

    delete process.env.LOCALAPPDATA
    const windowsHomeStore = resolveVaultUnlockStore(config, { platform: "win32", homeDir: "/home/tester" })
    expect(windowsHomeStore.location).toContain(path.join("/home/tester", ".ouro-cli", "vault-unlock-dpapi"))

    const linuxSpawn = vi.fn(() => ok("secret-tool 1.0\n"))
    expect(resolveVaultUnlockStore(config, { platform: "linux", spawnSync: linuxSpawn })).toMatchObject({
      kind: "linux-secret-service",
      secure: true,
    })
    expect(resolveVaultUnlockStore(config, { platform: "linux", store: "linux-secret-service", spawnSync: linuxSpawn })).toMatchObject({
      kind: "linux-secret-service",
      secure: true,
    })

    const plaintext = resolveVaultUnlockStore(config, { store: "plaintext-file", homeDir: "/tmp/ouro-test-home" })
    expect(plaintext.kind).toBe("plaintext-file")
    expect(plaintext.secure).toBe(false)
  })

  it("rejects unavailable or unknown store requests with repair text", () => {
    emitTestEvent("vault unlock store rejection")

    expect(() => resolveVaultUnlockStore(config, { platform: "linux", store: "macos-keychain" })).toThrow("only available on macOS")
    expect(() => resolveVaultUnlockStore(config, { platform: "darwin", store: "linux-secret-service" })).toThrow("only available on Linux")
    expect(() => resolveVaultUnlockStore(config, { platform: "darwin", store: "windows-dpapi" })).toThrow("only available on Windows")
    expect(() => resolveVaultUnlockStore(config, { store: "mystery-store" as never })).toThrow("unknown vault unlock store")

    const noSecretTool = vi.fn(() => missingCommand())
    expect(() => resolveVaultUnlockStore(config, { platform: "linux", store: "linux-secret-service", spawnSync: noSecretTool })).toThrow("requires the `secret-tool` command")

    const status = getVaultUnlockStatus(config, { platform: "linux", spawnSync: noSecretTool, readMachineIdentity: () => null })
    expect(status).toMatchObject({
      configured: false,
      stored: false,
    })
    expect(status.fix).toContain("No supported secure local secret store was found")
  })

  it("renders explicit create-first guidance for agents without a configured vault locator", () => {
    emitTestEvent("vault unlock missing locator guidance")

    const error = credentialVaultNotConfiguredError("slugger", "/bundles/slugger.ouro/agent.json")
    expect(error).toContain("credential vault is not configured in /bundles/slugger.ouro/agent.json")
    expect(error).toContain("ouro vault create --agent slugger")
    expect(isCredentialVaultNotConfiguredError(error)).toBe(true)
    expect(isCredentialVaultNotConfiguredError("vault locked")).toBe(false)

    const fix = vaultCreateRecoverFix("slugger")
    expect(fix).toBe("Run 'ouro vault create --agent slugger' to set up this agent's vault.")
    // nextStep parameter is accepted for backward compat but ignored in concise mode
    const fixWithNext = vaultCreateRecoverFix("slugger", "ignored step")
    expect(fixWithNext).toBe("Run 'ouro vault create --agent slugger' to set up this agent's vault.")

    const unlockFix = vaultUnlockReplaceRecoverFix("slugger")
    expect(unlockFix).toBe("Run 'ouro vault unlock --agent slugger' or 'ouro vault replace --agent slugger' if the secret is lost.")
    // nextStep parameter is accepted for backward compat but ignored in concise mode
    const unlockFixWithNext = vaultUnlockReplaceRecoverFix("slugger", "ignored step")
    expect(unlockFixWithNext).toBe("Run 'ouro vault unlock --agent slugger' or 'ouro vault replace --agent slugger' if the secret is lost.")
  })

  it("records canonical unlock self-heal only after validation callers invoke it", () => {
    emitTestEvent("vault unlock self-heal event")

    noteVaultUnlockSelfHeal(config, "macos-keychain", "https://vault.ouroboros.bot")

    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "repertoire.vault_unlock_self_healed",
      meta: expect.objectContaining({
        store: "macos-keychain",
        sourceServerUrl: "https://vault.ouroboros.bot",
        targetServerUrl: "https://vault.example.com",
      }),
    }))
  })

  it("falls back to the module spawnSync when linux store probing has no injected runner", async () => {
    emitTestEvent("vault unlock default spawnSync fallback")
    vi.resetModules()

    const defaultSpawnSync = vi.fn(() => ok("secret-tool 1.0\n"))
    vi.doMock("node:child_process", () => ({
      spawnSync: (...args: unknown[]) => defaultSpawnSync(...args),
    }))
    vi.doMock("../../nerves/runtime", () => ({
      emitNervesEvent: (...args: unknown[]) => mockEmitNervesEvent(...args),
    }))

    const { resolveVaultUnlockStore: resolveVaultUnlockStoreWithDefaultSpawn } = await import("../../repertoire/vault-unlock")
    const store = resolveVaultUnlockStoreWithDefaultSpawn(config, { platform: "linux" })

    expect(store).toMatchObject({
      kind: "linux-secret-service",
      secure: true,
    })
    expect(defaultSpawnSync).toHaveBeenCalledWith("secret-tool", ["--version"], { encoding: "utf8" })
  })

  it("writes and reads explicit plaintext unlock material with private file mode", () => {
    emitTestEvent("vault unlock plaintext roundtrip")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }

    const store = storeVaultUnlockSecret(config, "  local-unlock-material  ", deps)
    expect(store.kind).toBe("plaintext-file")
    expect(fs.statSync(store.location).mode & 0o777).toBe(0o600)
    expect(fs.statSync(path.dirname(store.location)).mode & 0o777).toBe(0o700)

    expect(readVaultUnlockSecret(config, deps)).toMatchObject({
      secret: "local-unlock-material",
      store,
    })
    expect(getVaultUnlockStatus(config, deps)).toMatchObject({
      configured: true,
      stored: true,
      store,
      fix: "Vault unlock secret is available on this machine.",
    })
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "repertoire.vault_unlock_loaded",
      message: "loaded vault unlock material from local store",
      meta: expect.objectContaining({ store: "plaintext-file", secure: false, hasAgentName: true }),
    }))
  })

  it("lets auto use an already-approved plaintext unlock fallback when no secure Linux store exists", () => {
    emitTestEvent("vault unlock auto plaintext fallback")
    const homeDir = tempHome()
    const plaintextDeps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }
    const store = storeVaultUnlockSecret(config, "local-unlock-material", plaintextDeps)

    const loaded = readVaultUnlockSecret(config, {
      homeDir,
      platform: "linux",
      spawnSync: vi.fn(() => fail("")) as VaultUnlockDeps["spawnSync"],
    })

    expect(loaded).toMatchObject({
      secret: "local-unlock-material",
      store,
    })
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "repertoire.vault_unlock_loaded",
      meta: expect.objectContaining({ store: "plaintext-file", secure: false, hasAgentName: true }),
    }))
  })

  it("lets auto use an already-approved plaintext unlock fallback when Linux Secret Service is unavailable", () => {
    emitTestEvent("vault unlock auto plaintext fallback when secret service is unavailable")
    const homeDir = tempHome()
    const plaintextDeps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }
    const store = storeVaultUnlockSecret(config, "local-unlock-material", plaintextDeps)

    const loaded = readVaultUnlockSecret(config, {
      homeDir,
      platform: "linux",
      spawnSync: vi.fn(() => missingCommand()) as VaultUnlockDeps["spawnSync"],
    })

    expect(loaded).toMatchObject({
      secret: "local-unlock-material",
      store,
    })
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "repertoire.vault_unlock_loaded",
      meta: expect.objectContaining({ store: "plaintext-file", secure: false, hasAgentName: true }),
    }))
  })

  it.each([
    ["secret-tool isn't installed", () => missingCommand()],
    ["secret-tool finds no D-Bus", (args: readonly string[]) => args[0] === "--version" ? ok() : fail("secret-tool: Cannot autolaunch D-Bus without X11 $DISPLAY")],
    ["nothing provides the Secret Service", (args: readonly string[]) => args[0] === "--version" ? ok() : fail("secret-tool: The name org.freedesktop.secrets was not provided by any .service files")],
  ])("seals the unlock to the machine on Linux when %s", (_what, answer) => {
    emitTestEvent("vault unlock auto sealed")
    const deps: VaultUnlockDeps = {
      homeDir: tempHome(),
      platform: "linux",
      spawnSync: vi.fn((_command: string, args: readonly string[]) => answer(args)) as VaultUnlockDeps["spawnSync"],
      readMachineIdentity: (source) => source === "machine-id" ? "made-up-machine" : null,
    }
    const store = storeVaultUnlockSecret(config, "local-unlock-material", deps)
    expect(store).toMatchObject({ kind: "sealed-file", secure: false })
    expect(fs.readFileSync(store.location, "utf8")).not.toContain("local-unlock-material")
    expect(readVaultUnlockSecret(config, deps)).toMatchObject({ secret: "local-unlock-material", store })
  })

  it("reads the newest unlock on Linux when a keyring goes away and comes back", () => {
    emitTestEvent("vault unlock newest wins")
    let answers = true
    let held = ""
    const deps: VaultUnlockDeps = {
      homeDir: tempHome(),
      platform: "linux",
      spawnSync: vi.fn((_command: string, args: readonly string[], options?: { input?: string }) => {
        if (args[0] === "--version") return ok()
        if (!answers) return fail("secret-tool: Cannot autolaunch D-Bus without X11 $DISPLAY")
        if (args[0] === "store") held = options?.input ?? ""
        return ok(held)
      }) as VaultUnlockDeps["spawnSync"],
      readMachineIdentity: () => "made-up-machine",
    }
    const save = (secret: string) => storeVaultUnlockSecret(config, secret, deps)
    const read = () => readVaultUnlockSecret(config, deps).secret

    save("first")
    answers = false
    const sealed = save("second")
    answers = true
    expect(read()).toBe("second")
    save("third")
    expect(fs.existsSync(sealed.location)).toBe(false)
    expect(read()).toBe("third")
  })

  it("doesn't take a locked Linux keyring for a missing one", () => {
    emitTestEvent("vault unlock auto locked keyring")
    const spawnSync = vi.fn((_command: string, args: readonly string[]) => args[0] === "--version" ? ok() : fail("secret-tool: Cannot create an item in a locked collection")) as VaultUnlockDeps["spawnSync"]
    expect(() => storeVaultUnlockSecret(config, "local-unlock-material", { homeDir: tempHome(), platform: "linux", spawnSync, readMachineIdentity: () => "made-up-machine" }))
      .toThrow("in a locked collection")
  })

  it("keeps auto strict when a Linux machine has no Secret Service, no identity to seal to and no plaintext fallback", () => {
    emitTestEvent("vault unlock auto plaintext fallback missing")
    const homeDir = tempHome()

    expect(() => readVaultUnlockSecret(config, {
      homeDir,
      readMachineIdentity: () => null,
      platform: "linux",
      spawnSync: vi.fn(() => missingCommand()) as VaultUnlockDeps["spawnSync"],
    })).toThrow("No supported secure local secret store was found")
  })

  it("honors a machine-level OURO_VAULT_UNLOCK_STORE choice when no --store is given", () => {
    emitTestEvent("vault unlock machine-level store choice")
    const homeDir = tempHome()
    const spawn = vi.fn(() => missingCommand()) as VaultUnlockDeps["spawnSync"]
    const env = { OURO_VAULT_UNLOCK_STORE: " plaintext-file " }

    const stored = storeVaultUnlockSecret(config, "local-unlock-material", { homeDir, platform: "linux", spawnSync: spawn, env })
    expect(stored.kind).toBe("plaintext-file")
    expect(readVaultUnlockSecret(config, { homeDir, platform: "linux", spawnSync: spawn, env })).toMatchObject({
      secret: "local-unlock-material",
      store: stored,
    })
    expect(spawn).not.toHaveBeenCalled()

    expect(resolveVaultUnlockStore(config, { homeDir, platform: "darwin", store: "auto", env }).kind).toBe("macos-keychain")
    expect(resolveVaultUnlockStore(config, { homeDir, platform: "darwin", env: { OURO_VAULT_UNLOCK_STORE: "  " } }).kind).toBe("macos-keychain")
    expect(() => resolveVaultUnlockStore(config, { homeDir, platform: "linux", env: { OURO_VAULT_UNLOCK_STORE: "keyring" } }))
      .toThrow("OURO_VAULT_UNLOCK_STORE='keyring' is not a vault unlock store")
    expect(() => resolveVaultUnlockStore(config, { homeDir, platform: "linux", spawnSync: spawn, env: {}, readMachineIdentity: () => null }))
      .toThrow("set OURO_VAULT_UNLOCK_STORE=plaintext-file for the ouro service and every ouro command")
  })

  it("keeps auto strict when an existing plaintext fallback has broad permissions", () => {
    emitTestEvent("vault unlock auto plaintext fallback permissions")
    const homeDir = tempHome()
    const plaintextDeps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }
    const store = storeVaultUnlockSecret(config, "local-unlock-material", plaintextDeps)
    fs.chmodSync(store.location, 0o644)

    expect(() => readVaultUnlockSecret(config, {
      homeDir,
      platform: "linux",
      spawnSync: vi.fn(() => fail("")) as VaultUnlockDeps["spawnSync"],
    })).toThrow("permissions are too broad")
  })

  it("reports missing plaintext material, empty input, and broad local file permissions", () => {
    emitTestEvent("vault unlock plaintext guards")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }

    expect(getVaultUnlockStatus(config, deps)).toMatchObject({
      configured: true,
      stored: false,
    })
    expect(() => readVaultUnlockSecret(config, deps)).toThrow("Ouro credential vault is locked")
    expect(() => storeVaultUnlockSecret(config, "   ", deps)).toThrow("vault unlock secret is required")

    const store = storeVaultUnlockSecret(config, "local-unlock-material", deps)
    fs.chmodSync(store.location, 0o644)
    expect(() => readVaultUnlockSecret(config, deps)).toThrow("permissions are too broad")
    expect(getVaultUnlockStatus(config, deps)).toMatchObject({
      configured: false,
      stored: false,
    })
  })

  it("explains locked vaults as missing local unlock material, not missing provider credentials", () => {
    emitTestEvent("vault unlock locked message local machine")
    const missingMacos = vi.fn(() => noKeychainItem())
    let message = ""

    try {
      readVaultUnlockSecret(config, {
        platform: "darwin",
        spawnSync: missingMacos as VaultUnlockDeps["spawnSync"],
      })
    } catch (error) {
      message = error instanceof Error ? error.message : String(error)
    }

    expect(message).toContain("Provider credentials are still stored in the agent vault; only this machine's saved copy")
    expect(message).toContain("Run `ouro vault unlock --agent slugger` and enter Slugger's Ouro vault unlock secret (")
    expect(message).toContain("It is not this computer's login password.")
    expect(message).not.toContain("macOS password")
    expect(message).toContain("ouro vault replace --agent slugger")
	    expect(message).toContain("ouro vault recover --agent slugger --from <json>")
	    expect(message).not.toContain("operator password manager")
	  })

  it("says what blocked the keychain and what to run when it refuses the unlock secret", () => {
    emitTestEvent("vault unlock keychain refusal")
    const refusals = [
      ["security: SecKeychainItemCreateFromContent (<default>): UNIX[Operation not permitted]", "Blocked by the sandbox this command runs in"],
      ["security: SecKeychainItemCreateFromContent (<default>): Unable to obtain authorization for this operation.", "Blocked by the sandbox this command runs in"],
      ["security: SecKeychainItemCreateFromContent (<default>): User interaction is not allowed.", "Blocked by macOS: the login keychain is locked"],
    ]
    for (const [detail, blocked] of refusals) {
      const spawnSync = vi.fn(() => fail(detail)) as VaultUnlockDeps["spawnSync"]
      let refused: unknown
      try {
        storeVaultUnlockSecret(config, "a secret", { platform: "darwin", spawnSync })
      } catch (error) {
        refused = error
      }
      expect(refused).toMatchObject({ code: "keychain-refused" })
      const { message } = refused as Error
      expect(message).toContain(`failed to store vault unlock secret in macOS Keychain: ${detail.replace(/\.$/, "")}. ${blocked}`)
      expect(message).toContain(" Fix: run it in a terminal")
      expect(message).not.toContain("a secret")
    }
  })

  it("takes a sandboxed keychain read for a refusal, not for a secret that was never saved", () => {
    emitTestEvent("vault unlock sandboxed keychain read")
    const detail = "security: SecKeychainSearchCreateFromAttributes: One or more parameters passed to a function were not valid.\nsecurity: SecKeychainSearchCopyNext: The specified item could not be found in the keychain."
    const spawnSync = vi.fn(() => ({ ...fail(detail), status: 44 })) as VaultUnlockDeps["spawnSync"]
    expect(() => readVaultUnlockSecret(config, { platform: "darwin", spawnSync })).toThrow("Blocked by the sandbox this command runs in")
  })

  it("reports a timed-out keychain read or removal rather than treating the vault secret as missing", () => {
    emitTestEvent("vault unlock keychain read timeout")
    const spawnSync = vi.fn(() => ({
      status: null, stdout: "", stderr: "",
      error: Object.assign(new Error("spawnSync security ETIMEDOUT"), { code: "ETIMEDOUT" }),
    })) as VaultUnlockDeps["spawnSync"]
    expect(() => clearVaultUnlockSecret(config, { platform: "darwin", spawnSync }))
      .toThrow("failed to clear vault unlock secret from macOS Keychain: the keychain did not respond")
    expect(spawnSync).toHaveBeenCalledWith("security", expect.arrayContaining(["delete-generic-password"]), { encoding: "utf8", timeout: 30_000, killSignal: "SIGKILL" })
    expect(() => readVaultUnlockSecret(config, { platform: "darwin", spawnSync }))
      .toThrow("the keychain did not respond; it may be locked")
    // Answer once, so the next test's keychain gets the long wait again.
    readVaultUnlockSecret(config, { platform: "darwin", spawnSync: vi.fn((command: string) => ok(command === "osascript" ? "open" : "secret")) as VaultUnlockDeps["spawnSync"] })
  })

  it("renders no-agent repair guidance for missing secure stores and locked stores", () => {
    emitTestEvent("vault unlock no agent repair guidance")
    const namelessConfig = { email: config.email, serverUrl: config.serverUrl }
    const noSecretTool = vi.fn(() => missingCommand())

    expect(() => resolveVaultUnlockStore(namelessConfig, { platform: "linux", spawnSync: noSecretTool, readMachineIdentity: () => null }))
      .toThrow("Run `ouro vault unlock --store plaintext-file`")

    const missingMacos = vi.fn(() => noKeychainItem())
    expect(() => readVaultUnlockSecret(namelessConfig, { platform: "darwin", spawnSync: missingMacos as VaultUnlockDeps["spawnSync"] }))
      .toThrow("Run `ouro vault unlock`")

    const homeDir = tempHome()
    expect(() => readVaultUnlockSecret(namelessConfig, { store: "plaintext-file", homeDir, platform: "linux" }))
      .toThrow("Run `ouro vault unlock --store plaintext-file`")
  })

  it("uses the real home directory only for path resolution when no homeDir override is supplied", () => {
    emitTestEvent("vault unlock default home path")

    const store = resolveVaultUnlockStore(config, { store: "plaintext-file" })

    expect(store.location).toContain(path.join(os.homedir(), [".ouro", "-cli"].join(""), "vault-unlock"))
  })

  it("uses macOS Keychain commands for read and write", () => {
    emitTestEvent("vault unlock macos commands")
    const spawn = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "find-generic-password") return ok("local-unlock-material\n")
      if (args[0] === "-i") return ok()
      return fail("unexpected command")
    })

    expect(readVaultUnlockSecret(config, { platform: "darwin", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }).secret)
      .toBe("local-unlock-material")
    expect(storeVaultUnlockSecret(config, "new-material", { platform: "darwin", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }))
      .toMatchObject({ kind: "macos-keychain" })
    // The secret goes in on standard input; a command line is readable by every process.
    expect(spawn).toHaveBeenLastCalledWith("security", ["-i"], { encoding: "utf8", input: expect.stringMatching(/^add-generic-password -U "-s" .* "-w" "new-material"\n$/), timeout: 30_000, killSignal: "SIGKILL" })

    const failedWrite = vi.fn(() => fail("access denied"))
    expect(() => storeVaultUnlockSecret(config, "new-material", { platform: "darwin", spawnSync: failedWrite as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to store vault unlock secret in macOS Keychain: access denied")

    const failedWriteNoStderr = vi.fn(() => fail(""))
    expect(() => storeVaultUnlockSecret(config, "new-material", { platform: "darwin", spawnSync: failedWriteNoStderr as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to store vault unlock secret in macOS Keychain")

    const nonStringRead = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "find-generic-password") return { status: 0, stdout: Buffer.from("local-unlock-material\n"), stderr: "" } as never
      return ok()
    })
    expect(() => readVaultUnlockSecret(config, { platform: "darwin", spawnSync: nonStringRead as VaultUnlockDeps["spawnSync"] }))
      .toThrow("Ouro credential vault is locked")

    const failedWriteNonStringStderr = vi.fn(() => failWithNonStringStderr())
    expect(() => storeVaultUnlockSecret(config, "new-material", { platform: "darwin", spawnSync: failedWriteNonStringStderr as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to store vault unlock secret in macOS Keychain")
  })

  it("reuses legacy macOS keychain accounts without rewriting before validation", () => {
    emitTestEvent("vault unlock macos alias fallback")
    const canonicalConfig = {
      ...config,
      serverUrl: "https://vault.ouro.bot",
    }
    const primaryAccount = "https://vault.ouro.bot:operator@example.com"
    const legacyAccount = "https://vault.ouroboros.bot:operator@example.com"
    const spawn = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "find-generic-password") {
        const account = String(args[4])
        if (account === primaryAccount) return fail("The specified item could not be found in the keychain.")
        if (account === legacyAccount) return ok("legacy-unlock-material\n")
      }
      return fail("unexpected command")
    })

    const loaded = readVaultUnlockSecret(canonicalConfig, { platform: "darwin", spawnSync: spawn as VaultUnlockDeps["spawnSync"] })
    expect(loaded.secret).toBe("legacy-unlock-material")
    expect(loaded.source).toMatchObject({ serverUrl: "https://vault.ouroboros.bot" })

    const lookupAccounts = spawn.mock.calls
      .filter((call: unknown[]) => Array.isArray(call[1]) && (call[1] as string[])[0] === "find-generic-password")
      .map((call: unknown[]) => String((call[1] as string[])[4]))
    expect(lookupAccounts).toEqual([primaryAccount, legacyAccount])
    expect(spawn).not.toHaveBeenCalledWith("security", expect.arrayContaining(["add-generic-password"]), expect.anything())
  })

  it("clears rejected macOS keychain unlock material", () => {
    emitTestEvent("vault unlock macos clear rejected")
    const canonicalConfig = {
      ...config,
      serverUrl: "https://vault.ouro.bot",
    }
    const primaryAccount = "https://vault.ouro.bot:operator@example.com"
    const legacyAccount = "https://vault.ouroboros.bot:operator@example.com"
    const deleted: string[] = []
    const spawn = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "delete-generic-password") {
        const account = String(args[4])
        if (account === primaryAccount || account === legacyAccount) {
          deleted.push(account)
          return ok()
        }
        return fail("The specified item could not be found in the keychain.")
      }
      return fail("unexpected command")
    })

    expect(clearVaultUnlockSecret(canonicalConfig, { platform: "darwin", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }))
      .toMatchObject({ kind: "macos-keychain" })
    expect(deleted).toEqual(expect.arrayContaining([primaryAccount, legacyAccount]))
  })

  it("surfaces macOS keychain clear failures", () => {
    emitTestEvent("vault unlock macos clear failure")
    const spawn = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "delete-generic-password") return fail("User interaction is not allowed.")
      return fail("unexpected command")
    })

    expect(() => clearVaultUnlockSecret(config, { platform: "darwin", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to clear vault unlock secret from macOS Keychain: User interaction is not allowed.")

    const spawnWithErrorObject = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "delete-generic-password") return fail("", "keychain daemon unavailable")
      return fail("unexpected command")
    })
    expect(() => clearVaultUnlockSecret(config, { platform: "darwin", spawnSync: spawnWithErrorObject as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to clear vault unlock secret from macOS Keychain: keychain daemon unavailable")

    const spawnWithNonStringStderr = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "delete-generic-password") {
        return { status: 1, stdout: "", stderr: Buffer.from(""), error: new Error("keychain daemon unavailable") } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
      }
      return fail("unexpected command")
    })
    expect(() => clearVaultUnlockSecret(config, { platform: "darwin", spawnSync: spawnWithNonStringStderr as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to clear vault unlock secret from macOS Keychain: keychain daemon unavailable")
  })

  it("surfaces macOS keychain read failures instead of relabeling them as a locked vault", () => {
    emitTestEvent("vault unlock macos read failure")
    const deniedRead = vi.fn(() => fail("User interaction is not allowed."))

    expect(() => readVaultUnlockSecret(config, {
      platform: "darwin",
      spawnSync: deniedRead as VaultUnlockDeps["spawnSync"],
    })).toThrow("failed to read vault unlock secret from macOS Keychain: User interaction is not allowed.")

    expect(getVaultUnlockStatus(config, {
      platform: "darwin",
      spawnSync: deniedRead as VaultUnlockDeps["spawnSync"],
    })).toMatchObject({
      configured: false,
      stored: false,
      error: expect.stringContaining("failed to read vault unlock secret from macOS Keychain: User interaction is not allowed. Blocked by macOS: "),
    })
  })

  it("uses macOS keychain command error text when stderr is empty", () => {
    emitTestEvent("vault unlock macos read error object")
    const deniedRead = vi.fn(() => fail("", "keychain daemon unavailable"))

    expect(() => readVaultUnlockSecret(config, {
      platform: "darwin",
      spawnSync: deniedRead as VaultUnlockDeps["spawnSync"],
    })).toThrow("failed to read vault unlock secret from macOS Keychain: keychain daemon unavailable")
  })

  it("never takes a macOS keychain failure that says nothing for a missing unlock secret", () => {
    emitTestEvent("vault unlock macos read non-string stderr")
    const deniedRead = vi.fn(() => ({
      status: 1,
      stdout: "",
      stderr: Buffer.from(""),
    }) as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>)

    expect(() => readVaultUnlockSecret(config, {
      platform: "darwin",
      spawnSync: deniedRead as VaultUnlockDeps["spawnSync"],
    })).toThrow("failed to read vault unlock secret from macOS Keychain: exit 1")
  })

  it("keeps legacy macOS keychain reads side-effect free", () => {
    emitTestEvent("vault unlock macos alias side-effect free")
    const canonicalConfig = {
      ...config,
      serverUrl: "https://vault.ouro.bot",
    }
    const primaryAccount = "https://vault.ouro.bot:operator@example.com"
    const legacyAccount = "https://vault.ouroboros.bot:operator@example.com"
    const spawn = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("security")
      if (args[0] === "find-generic-password") {
        const account = String(args[4])
        if (account === primaryAccount) return fail("The specified item could not be found in the keychain.")
        if (account === legacyAccount) return ok("legacy-unlock-material\n")
      }
      return fail("unexpected command")
    })

    const loaded = readVaultUnlockSecret(canonicalConfig, { platform: "darwin", spawnSync: spawn as VaultUnlockDeps["spawnSync"] })
    expect(loaded.secret).toBe("legacy-unlock-material")
    expect(spawn).not.toHaveBeenCalledWith("security", expect.arrayContaining(["add-generic-password"]), expect.anything())
  })

  it("uses Linux Secret Service commands for read and write", () => {
    emitTestEvent("vault unlock linux commands")
    const spawn = vi.fn((command: string, args: readonly string[], options: { input?: string } = {}) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "lookup") return ok("local-unlock-material\n")
      if (args[0] === "store") {
        expect(options.input).toBe("new-material")
        return ok()
      }
      return fail("unexpected command")
    })

    expect(readVaultUnlockSecret(config, { platform: "linux", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }).secret)
      .toBe("local-unlock-material")
    expect(storeVaultUnlockSecret(config, "new-material", { platform: "linux", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }))
      .toMatchObject({ kind: "linux-secret-service" })

    const failedWrite = vi.fn((command: string, args: readonly string[]) => args[0] === "--version" ? ok() : fail("collection locked"))
    expect(() => storeVaultUnlockSecret(config, "new-material", { platform: "linux", spawnSync: failedWrite as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to store vault unlock secret in Linux Secret Service: collection locked")

    const missingLookup = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "lookup") return ok("")
      return fail("unexpected command")
    })
    expect(() => readVaultUnlockSecret(config, { platform: "linux", spawnSync: missingLookup as VaultUnlockDeps["spawnSync"] }))
      .toThrow("Ouro credential vault is locked")

    const failedWriteNoStderr = vi.fn((command: string, args: readonly string[]) => args[0] === "--version" ? ok() : fail(""))
    expect(() => storeVaultUnlockSecret(config, "new-material", { platform: "linux", spawnSync: failedWriteNoStderr as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to store vault unlock secret in Linux Secret Service")

    const nonStringLookup = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "lookup") return { status: 0, stdout: Buffer.from("local-unlock-material\n"), stderr: "" } as never
      return fail("unexpected command")
    })
    expect(() => readVaultUnlockSecret(config, { platform: "linux", spawnSync: nonStringLookup as VaultUnlockDeps["spawnSync"] }))
      .toThrow("Ouro credential vault is locked")

    const failedWriteNonStringStderr = vi.fn((command: string, args: readonly string[]) => args[0] === "--version" ? ok() : failWithNonStringStderr())
    expect(() => storeVaultUnlockSecret(config, "new-material", { platform: "linux", spawnSync: failedWriteNonStringStderr as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to store vault unlock secret in Linux Secret Service")
  })

  it("reuses legacy Linux Secret Service accounts without rewriting before validation", () => {
    emitTestEvent("vault unlock linux alias fallback")
    const canonicalConfig = {
      ...config,
      serverUrl: "https://vault.ouro.bot",
    }
    const primaryAccount = "https://vault.ouro.bot:operator@example.com"
    const legacyAccount = "https://vault.ouroboros.bot:operator@example.com"
    const spawn = vi.fn((command: string, args: readonly string[], options: { input?: string } = {}) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "lookup") {
        const account = String(args[4])
        if (account === primaryAccount) return fail("not found")
        if (account === legacyAccount) return ok("legacy-unlock-material\n")
      }
      return fail("unexpected command")
    })

    const loaded = readVaultUnlockSecret(canonicalConfig, { platform: "linux", spawnSync: spawn as VaultUnlockDeps["spawnSync"] })
    expect(loaded.secret).toBe("legacy-unlock-material")
    expect(loaded.source).toMatchObject({ serverUrl: "https://vault.ouroboros.bot" })
    expect(spawn).not.toHaveBeenCalledWith("secret-tool", expect.arrayContaining(["store"]), expect.anything())
  })

  it("clears rejected Linux Secret Service unlock material", () => {
    emitTestEvent("vault unlock linux clear rejected")
    const canonicalConfig = {
      ...config,
      serverUrl: "https://vault.ouro.bot",
    }
    const primaryAccount = "https://vault.ouro.bot:operator@example.com"
    const legacyAccount = "https://vault.ouroboros.bot:operator@example.com"
    const cleared: string[] = []
    const spawn = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "clear") {
        const account = String(args[4])
        if (account === primaryAccount || account === legacyAccount) {
          cleared.push(account)
          return ok()
        }
        return fail("not found")
      }
      return fail("unexpected command")
    })

    expect(clearVaultUnlockSecret(canonicalConfig, { platform: "linux", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }))
      .toMatchObject({ kind: "linux-secret-service" })
    expect(cleared).toEqual(expect.arrayContaining([primaryAccount, legacyAccount]))
  })

  it("surfaces Linux Secret Service clear failures", () => {
    emitTestEvent("vault unlock linux clear failure")
    const spawn = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "clear") return fail("collection locked")
      return fail("unexpected command")
    })

    expect(() => clearVaultUnlockSecret(config, { platform: "linux", spawnSync: spawn as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to clear vault unlock secret from Linux Secret Service: collection locked")

    const spawnWithErrorObject = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "clear") return fail("", "secret service bus unavailable")
      return fail("unexpected command")
    })
    expect(() => clearVaultUnlockSecret(config, { platform: "linux", spawnSync: spawnWithErrorObject as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to clear vault unlock secret from Linux Secret Service: secret service bus unavailable")

    const spawnWithNonStringStderr = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      if (args[0] === "clear") {
        return { status: 1, stdout: "", stderr: Buffer.from(""), error: new Error("secret service bus unavailable") } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
      }
      return fail("unexpected command")
    })
    expect(() => clearVaultUnlockSecret(config, { platform: "linux", spawnSync: spawnWithNonStringStderr as VaultUnlockDeps["spawnSync"] }))
      .toThrow("failed to clear vault unlock secret from Linux Secret Service: secret service bus unavailable")
  })

  it("surfaces Linux Secret Service read failures instead of relabeling them as a locked vault", () => {
    emitTestEvent("vault unlock linux read failure")
    const deniedLookup = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      return fail("collection locked")
    })

    expect(() => readVaultUnlockSecret(config, {
      platform: "linux",
      spawnSync: deniedLookup as VaultUnlockDeps["spawnSync"],
    })).toThrow("failed to read vault unlock secret from Linux Secret Service: collection locked")
  })

  it("uses Linux Secret Service command error text when stderr is empty", () => {
    emitTestEvent("vault unlock linux read error object")
    const deniedLookup = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      return fail("", "secret service bus unavailable")
    })

    expect(() => readVaultUnlockSecret(config, {
      platform: "linux",
      spawnSync: deniedLookup as VaultUnlockDeps["spawnSync"],
    })).toThrow("failed to read vault unlock secret from Linux Secret Service: secret service bus unavailable")
  })

  it("treats Linux Secret Service failures with non-string stderr and no error detail as missing local unlock material", () => {
    emitTestEvent("vault unlock linux read non-string stderr")
    const deniedLookup = vi.fn((command: string, args: readonly string[]) => {
      expect(command).toBe("secret-tool")
      if (args[0] === "--version") return ok("secret-tool 1.0\n")
      return {
        status: 1,
        stdout: "",
        stderr: Buffer.from(""),
      } as ReturnType<NonNullable<VaultUnlockDeps["spawnSync"]>>
    })

    expect(() => readVaultUnlockSecret(config, {
      platform: "linux",
      spawnSync: deniedLookup as VaultUnlockDeps["spawnSync"],
    })).toThrow("Ouro credential vault is locked")
  })

  it("uses Windows DPAPI files without exposing local unlock material", () => {
    emitTestEvent("vault unlock windows dpapi")
    const homeDir = tempHome()
    const spawn = vi.fn((_command: string, _args: readonly string[], options: { input?: string } = {}) => {
      const payload = JSON.parse(options.input ?? "{}") as { mode: string }
      if (payload.mode === "protect") return ok("ciphertext\n")
      if (payload.mode === "unprotect") return ok(`${Buffer.from("local-unlock-material").toString("base64")}\n`)
      return fail("bad mode")
    })
    const deps: VaultUnlockDeps = { platform: "win32", homeDir, spawnSync: spawn as VaultUnlockDeps["spawnSync"] }

    const store = storeVaultUnlockSecret(config, "local-unlock-material", deps)
    expect(store.kind).toBe("windows-dpapi")
    expect(fs.readFileSync(store.location, "utf8")).toBe("ciphertext\n")
    expect(readVaultUnlockSecret(config, deps).secret).toBe("local-unlock-material")

    const emptyProtect = vi.fn((_command: string, _args: readonly string[], options: { input?: string } = {}) => {
      const payload = JSON.parse(options.input ?? "{}") as { mode: string }
      if (payload.mode === "protect") return { status: 0, stdout: Buffer.from(""), stderr: "" } as never
      return fail("unexpected mode")
    })
    const emptyStore = storeVaultUnlockSecret(config, "local-unlock-material", {
      platform: "win32",
      homeDir,
      spawnSync: emptyProtect as VaultUnlockDeps["spawnSync"],
    })
    expect(fs.readFileSync(emptyStore.location, "utf8")).toBe("\n")
  })

  it("asks Windows DPAPI in plain ASCII, so no console's character set can change a secret", () => {
    emitTestEvent("vault unlock windows dpapi ascii")
    const secret = "sk-é£😀 \"two\""
    const asked: string[] = []
    const scripts = new Set<string>()
    const spawn = vi.fn((_command: string, args: readonly string[], options: { input?: string } = {}) => {
      scripts.add(args.at(-1)!)
      asked.push(options.input!)
      const payload = JSON.parse(options.input!) as { secret?: string; ciphertext?: string }
      return ok(payload.secret === undefined ? payload.ciphertext! : Buffer.from(payload.secret).toString("base64"))
    })
    const deps: VaultUnlockDeps = { platform: "win32", homeDir: tempHome(), spawnSync: spawn as VaultUnlockDeps["spawnSync"] }

    storeVaultUnlockSecret(config, secret, deps)
    expect(readVaultUnlockSecret(config, deps).secret).toBe(secret)
    expect(asked[0]).toContain("sk-\\u00e9\\u00a3\\ud83d\\ude00")
    expect(asked.join("")).toMatch(/^[\x20-\x7e]+$/)
    // The engine's tests run its copy on Windows, so this one has to be the same.
    const engine = fs.readFileSync(path.join(process.cwd(), "engine/crates/ouro-vault/src/local.rs"), "utf8").replaceAll("\r", "")
    expect([...scripts]).toEqual([/const DPAPI_SCRIPT: &str = r#"([^]*?)"#;/.exec(engine)![1]])
  })

  it("reuses legacy Windows DPAPI files without rewriting before validation", () => {
    emitTestEvent("vault unlock windows dpapi alias fallback")
    const homeDir = tempHome()
    const legacyServerUrl = "https://vault.ouroboros.bot"
    const legacyPath = legacyWindowsDpapiPath(homeDir, legacyServerUrl, config.email)
    fs.mkdirSync(path.dirname(legacyPath), { recursive: true })
    fs.writeFileSync(legacyPath, "legacy-ciphertext\n", "utf8")

    const spawn = vi.fn((_command: string, _args: readonly string[], options: { input?: string } = {}) => {
      const payload = JSON.parse(options.input ?? "{}") as { mode: string }
      if (payload.mode === "unprotect") return ok(`${Buffer.from("legacy-unlock-material").toString("base64")}\n`)
      if (payload.mode === "protect") return fail("unexpected rewrite")
      return fail("bad mode")
    })
    const deps: VaultUnlockDeps = { platform: "win32", homeDir, spawnSync: spawn as VaultUnlockDeps["spawnSync"] }

    expect(readVaultUnlockSecret({ ...config, serverUrl: "https://vault.ouro.bot" }, deps).secret).toBe("legacy-unlock-material")

    const canonicalStore = resolveVaultUnlockStore({ ...config, serverUrl: "https://vault.ouro.bot" }, deps)
    expect(fs.existsSync(canonicalStore.location)).toBe(false)
  })

  it("clears rejected Windows DPAPI unlock files", () => {
    emitTestEvent("vault unlock windows dpapi clear rejected")
    const homeDir = tempHome()
    const legacyServerUrl = "https://vault.ouroboros.bot"
    const legacyPath = legacyWindowsDpapiPath(homeDir, legacyServerUrl, config.email)
    fs.mkdirSync(path.dirname(legacyPath), { recursive: true })
    fs.writeFileSync(legacyPath, "legacy-ciphertext\n", "utf8")

    const deps: VaultUnlockDeps = { platform: "win32", homeDir }

    clearVaultUnlockSecret({ ...config, serverUrl: "https://vault.ouro.bot" }, deps)

    const canonicalStore = resolveVaultUnlockStore({ ...config, serverUrl: "https://vault.ouro.bot" }, deps)
    expect(fs.existsSync(canonicalStore.location)).toBe(false)
    expect(fs.existsSync(legacyPath)).toBe(false)
  })

  it("reports Windows DPAPI protect and unprotect failures", () => {
    emitTestEvent("vault unlock windows dpapi failures")
    const homeDir = tempHome()
    const protectFail = vi.fn(() => fail("", "boom"))
    expect(() => storeVaultUnlockSecret(config, "local-unlock-material", {
      platform: "win32",
      homeDir,
      spawnSync: protectFail as VaultUnlockDeps["spawnSync"],
    })).toThrow("Windows DPAPI protect failed: boom")

    const store = resolveVaultUnlockStore(config, { platform: "win32", homeDir })
    fs.mkdirSync(path.dirname(store.location), { recursive: true })
    fs.writeFileSync(store.location, "ciphertext\n", "utf8")
    const unprotectFail = vi.fn(() => fail("bad cipher"))
    expect(() => readVaultUnlockSecret(config, {
      platform: "win32",
      homeDir,
      spawnSync: unprotectFail as VaultUnlockDeps["spawnSync"],
    })).toThrow("Windows DPAPI unprotect failed: bad cipher")

    const unprotectFailNoDetail = vi.fn(() => fail(""))
    expect(() => readVaultUnlockSecret(config, {
      platform: "win32",
      homeDir,
      spawnSync: unprotectFailNoDetail as VaultUnlockDeps["spawnSync"],
    })).toThrow("Windows DPAPI unprotect failed")

    const unprotectFailNonStringStderr = vi.fn(() => failWithNonStringStderr())
    expect(() => readVaultUnlockSecret(config, {
      platform: "win32",
      homeDir,
      spawnSync: unprotectFailNonStringStderr as VaultUnlockDeps["spawnSync"],
    })).toThrow("Windows DPAPI unprotect failed")
  })

  it("reports missing and empty Windows DPAPI files as locked", () => {
    emitTestEvent("vault unlock windows dpapi missing and empty")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { platform: "win32", homeDir, spawnSync: vi.fn(() => ok()) as VaultUnlockDeps["spawnSync"] }

    expect(() => readVaultUnlockSecret(config, deps)).toThrow("Ouro credential vault is locked")

    const store = resolveVaultUnlockStore(config, deps)
    fs.mkdirSync(path.dirname(store.location), { recursive: true })
    fs.writeFileSync(store.location, "\n", "utf8")
    expect(() => readVaultUnlockSecret(config, deps)).toThrow("Ouro credential vault is locked")

    fs.writeFileSync(store.location, "ciphertext\n", "utf8")
    const blankSecret = vi.fn((_command: string, _args: readonly string[], options: { input?: string } = {}) => {
      const payload = JSON.parse(options.input ?? "{}") as { mode: string }
      if (payload.mode === "unprotect") return ok("\n")
      return fail("bad mode")
    })
    expect(() => readVaultUnlockSecret(config, { platform: "win32", homeDir, spawnSync: blankSecret as VaultUnlockDeps["spawnSync"] }))
      .toThrow("Ouro credential vault is locked")
  })

  it("allows plaintext unlock files on Windows without POSIX chmod checks", () => {
    emitTestEvent("vault unlock plaintext windows")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "win32" }
    const store = storeVaultUnlockSecret(config, "local-unlock-material", deps)
    fs.chmodSync(store.location, 0o666)

    expect(readVaultUnlockSecret(config, deps).secret).toBe("local-unlock-material")
  })

  it("reuses legacy plaintext unlock files without rewriting before validation", () => {
    emitTestEvent("vault unlock plaintext alias fallback")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }
    const legacyPath = legacyPlaintextPath(homeDir, "https://vault.ouroboros.bot", config.email)
    fs.mkdirSync(path.dirname(legacyPath), { recursive: true, mode: 0o700 })
    fs.writeFileSync(legacyPath, "legacy-unlock-material", { encoding: "utf8", mode: 0o600 })
    fs.chmodSync(path.dirname(legacyPath), 0o700)
    fs.chmodSync(legacyPath, 0o600)

    expect(readVaultUnlockSecret({ ...config, serverUrl: "https://vault.ouro.bot" }, deps).secret).toBe("legacy-unlock-material")

    const canonicalStore = resolveVaultUnlockStore({ ...config, serverUrl: "https://vault.ouro.bot" }, deps)
    expect(fs.existsSync(canonicalStore.location)).toBe(false)
  })

  it("clears rejected plaintext unlock files", () => {
    emitTestEvent("vault unlock plaintext clear rejected")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }
    const legacyPath = legacyPlaintextPath(homeDir, "https://vault.ouroboros.bot", config.email)
    const legacyDir = path.dirname(legacyPath)
    fs.mkdirSync(legacyDir, { recursive: true, mode: 0o700 })
    fs.writeFileSync(legacyPath, "legacy-unlock-material", { encoding: "utf8", mode: 0o600 })
    fs.chmodSync(legacyDir, 0o700)
    fs.chmodSync(legacyPath, 0o600)

    clearVaultUnlockSecret({ ...config, serverUrl: "https://vault.ouro.bot" }, deps)

    const canonicalStore = resolveVaultUnlockStore({ ...config, serverUrl: "https://vault.ouro.bot" }, deps)
    expect(fs.existsSync(canonicalStore.location)).toBe(false)
    expect(fs.existsSync(legacyPath)).toBe(false)
  })

  it("deduplicates equivalent vault coordinates when clearing plaintext unlock files", () => {
    emitTestEvent("vault unlock plaintext clear dedupe")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }
    const canonicalConfig = { ...config, serverUrl: "https://vault.example.com" }
    const stored = storeVaultUnlockSecret(canonicalConfig, "local-unlock-material", deps)

    clearVaultUnlockSecret({ ...canonicalConfig, serverUrl: "https://vault.example.com/" }, deps)

    expect(fs.existsSync(stored.location)).toBe(false)
  })

  it("treats empty plaintext unlock files as locked", () => {
    emitTestEvent("vault unlock plaintext empty")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "plaintext-file", homeDir, platform: "linux" }
    const store = resolveVaultUnlockStore(config, deps)
    fs.mkdirSync(path.dirname(store.location), { recursive: true, mode: 0o700 })
    fs.writeFileSync(store.location, "\n", { encoding: "utf8", mode: 0o600 })
    fs.chmodSync(store.location, 0o600)

    expect(() => readVaultUnlockSecret(config, deps)).toThrow("Ouro credential vault is locked")
  })

  it("reports non-Error local store failures without exposing vault coordinates", () => {
    emitTestEvent("vault unlock status non-error failure")
    const deps = Object.defineProperty({}, "platform", {
      get() {
        throw "local platform unavailable"
      },
    }) as VaultUnlockDeps

    expect(getVaultUnlockStatus(config, deps)).toMatchObject({
      configured: false,
      stored: false,
      error: "local platform unavailable",
      fix: "local platform unavailable",
    })
  })
})

describe("vault unlock rejection record", () => {
  it("records a rejection in a private file every process can read, and clears it", () => {
    emitTestEvent("vault unlock rejection record round trip")
    const homeDir = tempHome()
    const dir = bitwardenAppDataDir("slugger", config, homeDir)
    expect(dir.startsWith(path.join(homeDir, ".ouro-cli", "bitwarden"))).toBe(true)
    expect(readVaultUnlockRejection(dir)).toBeNull()

    recordVaultUnlockRejection(dir, "bw CLI rejected the saved vault unlock secret", new Date("2026-10-10T00:00:00.000Z"))

    expect(readVaultUnlockRejection(dir)).toEqual({
      reason: "bw CLI rejected the saved vault unlock secret",
      rejectedAt: "2026-10-10T00:00:00.000Z",
    })
    expect(fs.statSync(path.join(dir, ".ouro-unlock-rejected")).mode & 0o777).toBe(0o600)

    clearVaultUnlockRejection(dir)
    expect(readVaultUnlockRejection(dir)).toBeNull()
    clearVaultUnlockRejection(dir)
    expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "repertoire.vault_unlock_rejection_cleared")).toHaveLength(1)
  })

  it("reads a malformed record as a rejection with defaults", () => {
    emitTestEvent("vault unlock rejection malformed record")
    const dir = bitwardenAppDataDir("slugger", config, tempHome())
    fs.mkdirSync(dir, { recursive: true })
    fs.writeFileSync(path.join(dir, ".ouro-unlock-rejected"), "{}")
    expect(readVaultUnlockRejection(dir)).toEqual({ reason: "rejected", rejectedAt: "" })
  })

  it("clears the agent's rejection when a secret is saved, even the same secret", () => {
    emitTestEvent("vault unlock store clears rejection")
    const homeDir = tempHome()
    const dir = bitwardenAppDataDir("slugger", config, homeDir)
    recordVaultUnlockRejection(dir, "rejected")

    storeVaultUnlockSecret(config, "local-unlock-material", { store: "plaintext-file", homeDir, platform: "linux" })

    expect(readVaultUnlockRejection(dir)).toBeNull()
  })

  it("leaves rejections alone when the saved secret names no agent", () => {
    emitTestEvent("vault unlock store without agent keeps rejection")
    const homeDir = tempHome()
    const dir = bitwardenAppDataDir("slugger", config, homeDir)
    recordVaultUnlockRejection(dir, "rejected")

    storeVaultUnlockSecret({ email: config.email, serverUrl: config.serverUrl }, "local-unlock-material", { store: "plaintext-file", homeDir, platform: "linux" })

    expect(readVaultUnlockRejection(dir)).not.toBeNull()
  })
})

describe("sealed-file vault unlock store", () => {
  const comet = (overrides: Record<string, string | null> = {}) => (source: string) => (
    source in overrides ? overrides[source]! : ({ "device-tree-serial": "7f3a19c2e0d4b6a1", "dbus-machine-id": "0123456789abcdef0123456789abcdef" } as Record<string, string>)[source] ?? null
  )

  it("uses an explicitly stored sealed unlock when the Mac keychain cannot be read", () => {
    emitTestEvent("vault unlock sealed fallback after keychain loss")
    const deps: VaultUnlockDeps = {
      homeDir: tempHome(),
      platform: "darwin",
      env: {},
      spawnSync: vi.fn(() => fail("User interaction is not allowed")) as VaultUnlockDeps["spawnSync"],
      readMachineIdentity: comet({ "io-platform-uuid": "test-mac-identity" }),
    }
    expect(() => readVaultUnlockSecret(config, deps)).toThrow("failed to read vault unlock secret from macOS Keychain")
    const store = storeVaultUnlockSecret(config, "synthetic-unlock-material", { ...deps, store: "sealed-file" })
    expect(readVaultUnlockSecret(config, deps)).toMatchObject({ store, secret: "synthetic-unlock-material" })
    expect(getVaultUnlockStatus(config, deps)).toMatchObject({ store, stored: true })
    expect(() => readVaultUnlockSecret(config, { ...deps, store: "macos-keychain" })).toThrow("failed to read vault unlock secret")
  })

  it("seals the secret to this machine's hardware serial and reads it back", () => {
    emitTestEvent("vault unlock sealed roundtrip")
    const homeDir = tempHome()
    const deps: VaultUnlockDeps = { store: "sealed-file", homeDir, platform: "linux", readMachineIdentity: comet() }

    const store = storeVaultUnlockSecret(config, "  sealed-unlock-material  ", deps)

    expect(store).toMatchObject({ kind: "sealed-file", secure: false })
    expect(store.location).toContain(path.join(".ouro-cli", "vault-unlock-sealed"))
    expect(fs.statSync(store.location).mode & 0o777).toBe(0o600)
    expect(fs.statSync(path.dirname(store.location)).mode & 0o777).toBe(0o700)
    const raw = fs.readFileSync(store.location, "utf8")
    expect(raw).not.toContain("sealed-unlock-material")
    expect(JSON.parse(raw)).toMatchObject({ schemaVersion: 1, source: "device-tree-serial" })
    expect(readVaultUnlockSecret(config, deps)).toMatchObject({ secret: "sealed-unlock-material", store })
    expect(clearVaultUnlockSecret(config, deps).kind).toBe("sealed-file")
    expect(fs.existsSync(store.location)).toBe(false)
  })

  it("is useless when copied to another machine, and says so", () => {
    emitTestEvent("vault unlock sealed copy")
    const homeDir = tempHome()
    storeVaultUnlockSecret(config, "sealed-unlock-material", { store: "sealed-file", homeDir, platform: "linux", readMachineIdentity: comet() })
    const elsewhere: VaultUnlockDeps = { store: "sealed-file", homeDir, platform: "linux", readMachineIdentity: comet({ "device-tree-serial": "0000000000000000" }) }
    expect(() => readVaultUnlockSecret(config, elsewhere)).toThrow(/sealed on another machine \(or this machine's device-tree-serial changed\)/)
    const noIdentity: VaultUnlockDeps = { ...elsewhere, readMachineIdentity: () => null }
    expect(() => readVaultUnlockSecret(config, noIdentity)).toThrow(/sealed on another machine/)
  })

  it("prefers hardware identity over machine-id files, and uses IOPlatformUUID on macOS", () => {
    emitTestEvent("vault unlock sealed sources")
    const homeDir = tempHome()
    const linux = storeVaultUnlockSecret(config, "a", { store: "sealed-file", homeDir, platform: "linux", readMachineIdentity: comet({ "device-tree-serial": null }) })
    expect(JSON.parse(fs.readFileSync(linux.location, "utf8")).source).toBe("dbus-machine-id")
    const mac = storeVaultUnlockSecret(config, "b", { store: "sealed-file", homeDir, platform: "darwin", readMachineIdentity: (source) => (source === "io-platform-uuid" ? "6F1C-UUID" : null) })
    expect(JSON.parse(fs.readFileSync(mac.location, "utf8")).source).toBe("io-platform-uuid")
    expect(readVaultUnlockSecret(config, { store: "sealed-file", homeDir, platform: "darwin", readMachineIdentity: (source) => (source === "io-platform-uuid" ? "6F1C-UUID" : null) })).toMatchObject({ secret: "b" })
  })

  it("refuses without a machine identity, off Linux and macOS, with loose permissions, or with a damaged file", () => {
    emitTestEvent("vault unlock sealed refusals")
    const homeDir = tempHome()
    expect(() => storeVaultUnlockSecret(config, "x", { store: "sealed-file", homeDir, platform: "linux", readMachineIdentity: () => "  " }))
      .toThrow(/needs a machine identity \(device-tree-serial, dmi-product-uuid, machine-id, dbus-machine-id\) and none is readable here; use plaintext-file/)
    expect(() => resolveVaultUnlockStore(config, { store: "sealed-file", homeDir, platform: "win32" })).toThrow(/available on Linux and macOS; this machine is win32\. Use windows-dpapi\./)
    const deps: VaultUnlockDeps = { store: "sealed-file", homeDir, platform: "linux", readMachineIdentity: comet() }
    const store = storeVaultUnlockSecret(config, "x", deps)
    fs.chmodSync(store.location, 0o644)
    expect(() => readVaultUnlockSecret(config, deps)).toThrow(/permissions are too broad; run chmod 600/)
    fs.writeFileSync(store.location, "not json", { mode: 0o600 })
    fs.chmodSync(store.location, 0o600)
    expect(() => readVaultUnlockSecret(config, deps)).toThrow(/is not readable JSON/)
    fs.writeFileSync(store.location, JSON.stringify({ schemaVersion: 2, source: "device-tree-serial", iv: "", tag: "", ciphertext: "" }))
    expect(() => readVaultUnlockSecret(config, deps)).toThrow(/sealed on another machine/)
    fs.writeFileSync(store.location, JSON.stringify({ schemaVersion: 1 }))
    expect(() => readVaultUnlockSecret(config, deps)).toThrow(/sealed on another machine \(or this machine's identity changed\)/)
    fs.writeFileSync(store.location, JSON.stringify({ schemaVersion: 1, source: "toString", iv: "", tag: "", ciphertext: "" }))
    expect(() => readVaultUnlockSecret(config, deps)).toThrow(/sealed on another machine \(or this machine's toString changed\)/)
  })

  it("answers from a sealed copy without asking for a locked keychain's password, and asks when the copy is no use", () => {
    emitTestEvent("vault unlock sealed copy beside a locked keychain")
    const homeDir = tempHome()
    const identity = (value: string): VaultUnlockDeps["readMachineIdentity"] => (source) => (source === "io-platform-uuid" ? value : null)
    storeVaultUnlockSecret(config, "sealed-unlock-material", { store: "sealed-file", homeDir, platform: "darwin", readMachineIdentity: identity("6F1C-UUID") })
    const asked: string[] = []
    const spawnSync = ((command: string) => {
      asked.push(command)
      return command === "osascript" ? ok("locked\n") : fail("security: User interaction is not allowed.")
    }) as unknown as VaultUnlockDeps["spawnSync"]
    const deps: VaultUnlockDeps = { homeDir, platform: "darwin", spawnSync }
    expect(readVaultUnlockSecret(config, { ...deps, readMachineIdentity: identity("6F1C-UUID") })).toMatchObject({ secret: "sealed-unlock-material", store: { kind: "sealed-file" } })
    expect(asked).toEqual(["osascript"])
    asked.length = 0
    expect(() => readVaultUnlockSecret(config, { ...deps, readMachineIdentity: identity("another") })).toThrow(/sealed on another machine/)
    expect(asked).toEqual(["security"])
  })

  it("has nothing to read before a secret is sealed", () => {
    emitTestEvent("vault unlock sealed empty")
    const deps: VaultUnlockDeps = { store: "sealed-file", homeDir: tempHome(), platform: "linux", readMachineIdentity: comet() }
    expect(getVaultUnlockStatus(config, deps)).toMatchObject({ configured: true, stored: false, store: { kind: "sealed-file" } })
  })

  it("is accepted from the machine-level environment setting", () => {
    emitTestEvent("vault unlock sealed env")
    expect(resolveVaultUnlockStore(config, { homeDir: tempHome(), platform: "linux", env: { OURO_VAULT_UNLOCK_STORE: "sealed-file" } }).kind).toBe("sealed-file")
  })
})
