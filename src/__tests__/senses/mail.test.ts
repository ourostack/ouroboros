import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { provisionMailboxRegistry } from "../../mailroom/core"
import { FileMailroomStore, ingestRawMailToStore, type MailroomStore } from "../../mailroom/file-store"
import { cacheRuntimeCredentialConfig, resetRuntimeCredentialConfigCache } from "../../heart/runtime-credentials"
import { resetIdentity } from "../../heart/identity"
import { startMailSenseApp, type MailKeyCoverage, type MailSenseApp } from "../../senses/mail"
import type { MailroomRegistry } from "../../mailroom/core"
import * as nervesRuntime from "../../nerves/runtime"

const tempRoots: string[] = []
const originalHome = process.env.HOME

function tempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-mail-sense-"))
  tempRoots.push(dir)
  return dir
}

function readJson<T>(filePath: string): T {
  return JSON.parse(fs.readFileSync(filePath, "utf-8")) as T
}

function pendingBodies(agentRoot: string): string[] {
  const pendingDir = path.join(agentRoot, "state", "pending", "self", "inner", "dialog")
  return pendingBodiesFromDir(pendingDir)
}

function pendingBodiesFromDir(pendingDir: string): string[] {
  return fs.readdirSync(pendingDir)
    .filter((name) => name.endsWith(".json"))
    .map((name) => readJson<{ content?: string }>(path.join(pendingDir, name)).content ?? "")
}

afterEach(() => {
  vi.useRealTimers()
  if (originalHome === undefined) delete process.env.HOME
  else process.env.HOME = originalHome
  resetIdentity()
  resetRuntimeCredentialConfigCache()
  vi.restoreAllMocks()
  for (const dir of tempRoots.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("mail sense runtime", () => {
  it("starts ingress, scans Screener into inner pending attention, and writes runtime state", async () => {
    const homeRoot = tempDir()
    process.env.HOME = homeRoot
    const agentRoot = path.join(homeRoot, "AgentBundles", "slugger.ouro")
    const storePath = path.join(agentRoot, "state", "mailroom")
    const registryPath = path.join(storePath, "registry.json")
    fs.mkdirSync(storePath, { recursive: true })
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    fs.writeFileSync(registryPath, `${JSON.stringify(registry, null, 2)}\n`, "utf-8")
    const store = new FileMailroomStore({ rootDir: storePath })
    await ingestRawMailToStore({
      registry,
      store,
      envelope: {
        mailFrom: "newperson@example.com",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from([
        "From: New Person <newperson@example.com>",
        "To: Slugger <slugger@ouro.bot>",
        "Subject: Hello",
        "",
        "PRIVATE BODY SHOULD NOT BE IN THE PENDING NUDGE.",
      ].join("\r\n")),
    })
    cacheRuntimeCredentialConfig("slugger", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        registryPath,
        storePath,
        privateKeys: keys,
        smtpPort: 0,
        httpPort: 0,
        attentionIntervalMs: 5_000,
      },
    })

    const interval = vi.fn(() => "timer")
    const clearInterval = vi.fn()
    const app = await startMailSenseApp({
      agentName: "slugger",
      now: () => 1_777_000_000_000,
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      setIntervalFn: interval,
      clearIntervalFn: clearInterval,
    })

    expect(typeof app.smtpPort).toBe("number")
    expect(typeof app.httpPort).toBe("number")
    expect(interval).toHaveBeenCalledWith(expect.any(Function), 5_000)
    const runtime = readJson<{ status: string; mailboxAddress: string; lastQueuedCount: number }>(app.runtimeStatePath)
    expect(runtime).toEqual(expect.objectContaining({
      status: "running",
      mailboxAddress: "slugger@ouro.bot",
      lastQueuedCount: 1,
    }))
    expect(pendingBodies(agentRoot)[0]).toContain("newperson@example.com")
    expect(pendingBodies(agentRoot)[0]).not.toContain("PRIVATE BODY")

    await app.stop()
    expect(clearInterval).toHaveBeenCalledWith("timer")
    expect(readJson<{ status: string }>(app.runtimeStatePath).status).toBe("stopped")
  })

  it("keeps the process alive and emits a scan error when attention scanning fails", async () => {
    const homeRoot = tempDir()
    process.env.HOME = homeRoot
    const agentRoot = path.join(homeRoot, "AgentBundles", "slugger.ouro")
    const registryPath = path.join(agentRoot, "state", "mailroom", "registry.json")
    fs.mkdirSync(path.dirname(registryPath), { recursive: true })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    fs.writeFileSync(registryPath, `${JSON.stringify(registry, null, 2)}\n`, "utf-8")
    let scans = 0
    let intervalCallback: (() => void) | undefined
    const store = {
      listScreenerCandidates: async () => {
        scans += 1
        return Promise.reject(scans === 1 ? "scan boom" : new Error("scan boom again"))
      },
    } as unknown as MailroomStore
    const close = vi.fn((callback: () => void) => callback())
    const fakeServer = (port: number) => ({
      address: () => ({ address: "127.0.0.1", family: "IPv4", port }),
      close,
    })
    const app = await startMailSenseApp({
      agentName: "slugger",
      now: () => 1_777_000_000_000,
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          registryPath,
          privateKeys: { key: "secret" },
        },
        store,
        storeKind: "file",
        storeLabel: "fake",
      }),
      startIngress: () => ({
        smtp: fakeServer(2525),
        health: fakeServer(8080),
      }) as never,
      setIntervalFn: (callback) => {
        intervalCallback = callback
        return "timer"
      },
      clearIntervalFn: vi.fn(),
    })

    expect(app.smtpPort).toBe(2525)
    expect(app.httpPort).toBe(8080)
    intervalCallback?.()
    await new Promise((resolve) => setImmediate(resolve))
    await app.stop()
    expect(close).toHaveBeenCalledTimes(2)
  })

  it("fails fast when runtime mail config is unavailable or missing registryPath", async () => {
    await expect(startMailSenseApp({
      agentName: "slugger",
      refreshRuntime: async () => ({
        ok: false,
        itemPath: "vault:slugger:runtime/config",
        reason: "missing",
        error: "missing",
      }),
      resolveReader: () => ({
        ok: false,
        agentName: "slugger",
        reason: "auth-required",
        error: "AUTH_REQUIRED:mailroom -- missing runtime/config",
      }),
    })).rejects.toThrow("AUTH_REQUIRED:mailroom")

    await expect(startMailSenseApp({
      agentName: "slugger",
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { key: "secret" },
        },
        store: new FileMailroomStore({ rootDir: tempDir() }),
        storeKind: "file",
        storeLabel: "missing-registry",
      }),
    })).rejects.toThrow("missing mailroom.registryPath")
  })

  it("scans hosted Blob mail without starting local SMTP ingress", async () => {
    const homeRoot = tempDir()
    process.env.HOME = homeRoot
    const agentRoot = path.join(homeRoot, "AgentBundles", "slugger.ouro")
    const startIngress = vi.fn()
    const store = {
      listScreenerCandidates: async () => [{
        schemaVersion: 1,
        id: "candidate_hosted",
        agentId: "slugger",
        mailboxId: "mailbox_slugger",
        messageId: "mail_hosted",
        senderEmail: "newperson@example.com",
        senderDisplay: "New Person",
        recipient: "slugger@ouro.bot",
        placement: "screener",
        status: "pending",
        trustReason: "native agent mailbox default screener",
        firstSeenAt: "2026-04-22T20:00:00.000Z",
        lastSeenAt: "2026-04-22T20:00:00.000Z",
        messageCount: 1,
      }],
    } as unknown as MailroomStore

    const app = await startMailSenseApp({
      agentName: "slugger",
      now: () => 1_777_000_000_000,
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          azureAccountUrl: "https://stourotest.blob.core.windows.net",
          azureContainer: "mailroom",
          privateKeys: { mail_slugger_native: "secret" },
          attentionIntervalMs: 5_000,
        },
        store,
        storeKind: "azure-blob",
        storeLabel: "https://stourotest.blob.core.windows.net/mailroom",
      }),
      startIngress,
      setIntervalFn: () => "timer",
      clearIntervalFn: vi.fn(),
    })

    expect(startIngress).not.toHaveBeenCalled()
    expect(app.smtpPort).toBeNull()
    expect(app.httpPort).toBeNull()
    const runtime = readJson<{ status: string; storeKind: string; storeLabel: string; lastQueuedCount: number }>(app.runtimeStatePath)
    expect(runtime).toEqual(expect.objectContaining({
      status: "running",
      storeKind: "azure-blob",
      storeLabel: "https://stourotest.blob.core.windows.net/mailroom",
      lastQueuedCount: 1,
    }))
    expect(pendingBodies(agentRoot)[0]).toContain("newperson@example.com")

    await app.stop()
  })

  it("keeps hosted Blob mail sense alive when Blob attention scanning fails", async () => {
    const homeRoot = tempDir()
    process.env.HOME = homeRoot
    const startIngress = vi.fn()
    const store = {
      listScreenerCandidates: async () => {
        throw new Error("DefaultAzureCredential authentication failed")
      },
    } as unknown as MailroomStore

    const app = await startMailSenseApp({
      agentName: "slugger",
      now: () => 1_777_000_000_000,
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          azureAccountUrl: "https://stourotest.blob.core.windows.net",
          azureContainer: "mailroom",
          privateKeys: { mail_slugger_native: "secret" },
          attentionIntervalMs: 5_000,
        },
        store,
        storeKind: "azure-blob",
        storeLabel: "https://stourotest.blob.core.windows.net/mailroom",
      }),
      startIngress,
      setIntervalFn: () => "timer",
      clearIntervalFn: vi.fn(),
    })

    expect(startIngress).not.toHaveBeenCalled()
    expect(app.smtpPort).toBeNull()
    expect(app.httpPort).toBeNull()
    expect(fs.existsSync(app.runtimeStatePath)).toBe(true)
    expect(readJson<{ status: string; storeKind: string; lastQueuedCount: number; lastScanAt: string | null }>(app.runtimeStatePath)).toEqual(expect.objectContaining({
      status: "running",
      storeKind: "azure-blob",
      lastQueuedCount: 0,
    }))

    await app.stop()
    const runtime = readJson<{ status: string; storeKind: string; lastQueuedCount: number; lastScanAt: string | null }>(app.runtimeStatePath)
    expect(runtime).toEqual(expect.objectContaining({
      status: "stopped",
      storeKind: "azure-blob",
      lastQueuedCount: 0,
      lastScanAt: expect.any(String),
    }))
  })

  it("supports servers without address helpers and scans on the interval callback", async () => {
    const homeRoot = tempDir()
    process.env.HOME = homeRoot
    const agentRoot = path.join(homeRoot, "AgentBundles", "slugger.ouro")
    const registryPath = path.join(agentRoot, "state", "mailroom", "registry.json")
    fs.mkdirSync(path.dirname(registryPath), { recursive: true })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    fs.writeFileSync(registryPath, `${JSON.stringify(registry, null, 2)}\n`, "utf-8")
    const store = new FileMailroomStore({ rootDir: path.join(agentRoot, "state", "mailroom") })
    let intervalCallback: (() => void) | undefined
    const close = vi.fn((callback: () => void) => callback())
    const serverWithoutAddress = { close }

    const app = await startMailSenseApp({
      agentName: "slugger",
      now: () => 1_777_000_000_000,
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          registryPath,
          privateKeys: { key: "secret" },
          smtpPort: -1,
          httpPort: 70000,
          host: "0.0.0.0",
          attentionIntervalMs: 1,
        },
        store,
        storeKind: "file",
        storeLabel: "no-address",
      }),
      startIngress: () => ({
        smtp: serverWithoutAddress,
        health: serverWithoutAddress,
      }) as never,
      setIntervalFn: (callback) => {
        intervalCallback = callback
        return "timer"
      },
      clearIntervalFn: vi.fn(),
    })

    expect(app.smtpPort).toBeNull()
    expect(app.httpPort).toBeNull()
    expect(intervalCallback).toBeTruthy()
    intervalCallback?.()
    await new Promise((resolve) => setImmediate(resolve))
    await app.stop()
    expect(close).toHaveBeenCalledTimes(2)
  })

  it("uses default interval wiring and rescans on the runtime timer", async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date("2026-04-21T20:00:00.000Z"))
    const homeRoot = tempDir()
    process.env.HOME = homeRoot
    const agentRoot = path.join(homeRoot, "AgentBundles", "slugger.ouro")
    const registryPath = path.join(agentRoot, "state", "mailroom", "registry.json")
    fs.mkdirSync(path.dirname(registryPath), { recursive: true })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    fs.writeFileSync(registryPath, `${JSON.stringify(registry, null, 2)}\n`, "utf-8")
    const store = {
      listScreenerCandidates: vi.fn(async () => []),
    } as unknown as MailroomStore
    const close = vi.fn((callback: () => void) => callback())
    const fakeServer = (port: number) => ({
      address: () => ({ address: "127.0.0.1", family: "IPv4", port }),
      close,
    })

    const app = await startMailSenseApp({
      agentName: "slugger",
      refreshRuntime: async () => {
        throw new Error("vault refresh unavailable")
      },
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          registryPath,
          privateKeys: { key: "secret" },
          attentionIntervalMs: 1,
        },
        store,
        storeKind: "file",
        storeLabel: "timer",
      }),
      startIngress: () => ({
        smtp: fakeServer(2525),
        health: fakeServer(8080),
      }) as never,
    })

    expect(store.listScreenerCandidates).toHaveBeenCalledTimes(1)
    await vi.advanceTimersByTimeAsync(5_000)
    expect(store.listScreenerCandidates).toHaveBeenCalledTimes(2)
    await app.stop()
    expect(close).toHaveBeenCalledTimes(2)
  })

  it("accepts listening server wrappers and address objects without numeric ports", async () => {
    const homeRoot = tempDir()
    process.env.HOME = homeRoot
    const agentRoot = path.join(homeRoot, "AgentBundles", "slugger.ouro")
    const registryPath = path.join(agentRoot, "state", "mailroom", "registry.json")
    fs.mkdirSync(path.dirname(registryPath), { recursive: true })
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    fs.writeFileSync(registryPath, `${JSON.stringify(registry, null, 2)}\n`, "utf-8")
    const store = new FileMailroomStore({ rootDir: path.join(agentRoot, "state", "mailroom") })
    const close = vi.fn((callback: () => void) => callback())
    const addressWithoutPort = {
      address: () => ({ address: "127.0.0.1", family: "IPv4" }),
      close,
    }
    const wrappedListening = {
      server: {
        listening: true,
        once: vi.fn(),
      },
      close,
    }

    const app = await startMailSenseApp({
      agentName: "slugger",
      now: () => 1_777_000_000_000,
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          registryPath,
          privateKeys: { key: "secret" },
        },
        store,
        storeKind: "file",
        storeLabel: "wrapped",
      }),
      startIngress: () => ({
        smtp: addressWithoutPort,
        health: wrappedListening,
      }) as never,
      setIntervalFn: () => "timer",
      clearIntervalFn: vi.fn(),
    })

    expect(app.smtpPort).toBeNull()
    expect(app.httpPort).toBeNull()
    await app.stop()
    expect(wrappedListening.server.once).not.toHaveBeenCalled()
  })
})

// ── Mail key coverage ─────────────────────────────────────────────────────
//
// The 2026-07-24 incident shape: Mail Control minted `mail_slugger-hey_6e7b...`
// hosted-side and the registry declared it, but the private half was never
// persisted to the agent vault. Every message encrypted to it between
// 2026-07-24T12:23Z and 2026-07-25T11:35Z is permanently unreadable, and
// nothing surfaced the gap for 23 hours. These tests pin the detection.

function registryFixture(input: {
  mailboxes?: Array<{ agentId: string; keyId: string }>
}): MailroomRegistry {
  return {
    schemaVersion: 1,
    domain: "ouro.bot",
    mailboxes: (input.mailboxes ?? []).map((entry, index) => ({
      agentId: entry.agentId,
      mailboxId: `mailbox_${index}`,
      canonicalAddress: `${entry.agentId.toLowerCase()}@ouro.bot`,
      keyId: entry.keyId,
      publicKeyPem: "-----BEGIN PUBLIC KEY-----\n",
      defaultPlacement: "screener",
    })),
  }
}

function hostedStore(): MailroomStore {
  return { listScreenerCandidates: async () => [] } as unknown as MailroomStore
}

async function startHostedMailSense(input: {
  vaultConfig?: Record<string, unknown>
  readRegistry: () => Promise<MailroomRegistry>
  agentName?: string
}): Promise<MailSenseApp> {
  const agentName = input.agentName ?? "slugger"
  if (input.vaultConfig) cacheRuntimeCredentialConfig(agentName, input.vaultConfig)
  return startMailSenseApp({
    agentName,
    now: () => 1_777_000_000_000,
    refreshRuntime: async () => ({
      ok: true,
      itemPath: `vault:${agentName}:runtime/config`,
      config: {},
      revision: "test",
      updatedAt: new Date(0).toISOString(),
    }),
    resolveReader: () => ({
      ok: true,
      agentName,
      config: {
        mailboxAddress: `${agentName.toLowerCase()}@ouro.bot`,
        azureAccountUrl: "https://stourotest.blob.core.windows.net",
        azureContainer: "mailroom",
        registryContainer: "mailroom",
        registryBlob: "registry.json",
        privateKeys: { mail_slugger_native: "secret" },
        attentionIntervalMs: 5_000,
      },
      store: hostedStore(),
      storeKind: "azure-blob",
      storeLabel: "https://stourotest.blob.core.windows.net/mailroom",
    }),
    readRegistry: input.readRegistry,
    startIngress: vi.fn(),
    setIntervalFn: () => "timer",
    clearIntervalFn: vi.fn(),
  })
}

function readCoverage(app: MailSenseApp): MailKeyCoverage {
  return readJson<{ keyCoverage: MailKeyCoverage }>(app.runtimeStatePath).keyCoverage
}

describe("mail sense key coverage", () => {
  it("records covered when every registry-declared key id has a vault private key", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: {
            mail_slugger_native: "PRIVATE",
            "mail_slugger-hey_4c628d031cbe560c": "PRIVATE",
          },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }, { agentId: "slugger", keyId: "mail_slugger-hey_4c628d031cbe560c" }],
      }),
    })

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "covered",
      declaredKeyIds: ["mail_slugger_native", "mail_slugger-hey_4c628d031cbe560c"],
      absentKeyIds: [],
      reason: null,
    }))

    await app.stop()
  })

  it("records absent for a key the registry declares that was never persisted to the vault", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: {
            mail_slugger_native: "PRIVATE",
            "mail_slugger-hey_4c628d031cbe560c": "PRIVATE",
          },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }, { agentId: "slugger", keyId: "mail_slugger-hey_6e7b4bfa34c0b826" }],
      }),
    })

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "absent",
      absentKeyIds: ["mail_slugger-hey_6e7b4bfa34c0b826"],
    }))

    await app.stop()
  })

  it("records could-not-verify, never absent, when the registry cannot be read", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => {
        throw new Error("mailroom registry blob not found")
      },
    })

    const coverage = readCoverage(app)
    expect(coverage.status).toBe("could-not-verify")
    expect(coverage.absentKeyIds).toEqual([])
    expect(coverage.reason).toContain("mailroom registry blob not found")

    await app.stop()
  })

  it("records could-not-verify when the vault read is unavailable", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      readRegistry: async () => registryFixture({
        mailboxes: [
          { agentId: "slugger", keyId: "mail_slugger_native" }],
      }),
    })

    const coverage = readCoverage(app)
    expect(coverage.status).toBe("could-not-verify")
    expect(coverage.absentKeyIds).toEqual([])
    expect(coverage.reason).toContain("missing")

    await app.stop()
  })

  it("records could-not-verify when the vault config carries no mailroom private keys", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: { mailroom: { mailboxAddress: "slugger@ouro.bot" } },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }],
      }),
    })

    const coverage = readCoverage(app)
    expect(coverage.status).toBe("could-not-verify")
    expect(coverage.reason).toContain("mailroom.privateKeys")

    await app.stop()
  })

  it("records could-not-verify when the vault config carries no mailroom section at all", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: { workSubstrate: { mode: "hosted" } },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }],
      }),
    })

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "could-not-verify",
      reason: expect.stringContaining("mailroom.privateKeys"),
    }))

    await app.stop()
  })

  it("counts a declared key whose stored private half is blank as absent", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: {
            mail_slugger_native: "PRIVATE",
            "mail_slugger-hey_blank": "   ",
            "mail_slugger-hey_nonstring": 42,
          },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" },
          { agentId: "slugger", keyId: "mail_slugger-hey_blank" },
          { agentId: "slugger", keyId: "mail_slugger-hey_nonstring" },
        ],
      }),
    })

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "absent",
      absentKeyIds: ["mail_slugger-hey_blank", "mail_slugger-hey_nonstring"],
    }))

    await app.stop()
  })

  it("skips registry records that declare a blank key id", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }, { agentId: "slugger", keyId: "" }],
      }),
    })

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "covered",
      declaredKeyIds: ["mail_slugger_native"],
    }))

    await app.stop()
  })

  it("records could-not-verify when the registry read rejects with a non-Error value", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => {
        throw "registry rejected as a bare string"
      },
    })

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "could-not-verify",
      reason: "registry rejected as a bare string",
    }))

    await app.stop()
  })

  it("records could-not-verify when the registry declares no keys for this agent", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "otheragent", keyId: "mail_otheragent_native" }, { agentId: "otheragent", keyId: "mail_otheragent-hey_deadbeef" }],
      }),
    })

    const coverage = readCoverage(app)
    expect(coverage.status).toBe("could-not-verify")
    expect(coverage.declaredKeyIds).toEqual([])
    expect(coverage.absentKeyIds).toEqual([])

    await app.stop()
  })

  // The harness sends `agentId: agent` verbatim to hosted Mail Control
  // (cli-exec.ts basePayload) while this repo's own hosted ensure-response
  // fixture returns the lowercased form for the same request, so the id in a
  // registry record can differ from the sense's agent name by case alone.
  // Matching case-sensitively would silently declare nothing and report
  // could-not-verify forever, which is the blind spot this probe exists to end.
  it("matches registry records whose agent id differs only by case", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "Slugger", keyId: "mail_slugger_native" }, { agentId: "SLUGGER", keyId: "mail_slugger-hey_6e7b4bfa34c0b826" }],
      }),
    })

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "absent",
      declaredKeyIds: ["mail_slugger_native", "mail_slugger-hey_6e7b4bfa34c0b826"],
      absentKeyIds: ["mail_slugger-hey_6e7b4bfa34c0b826"],
    }))

    await app.stop()
  })

  it("never blocks sense startup when the coverage probe throws outright", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: () => {
        throw new Error("synchronous registry explosion")
      },
    })

    const coverage = readCoverage(app)
    expect(coverage.status).toBe("could-not-verify")
    expect(coverage.reason).toContain("synchronous registry explosion")

    await app.stop()
  })

  it("treats a malformed registry document as could-not-verify", async () => {
    process.env.HOME = tempDir()
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => ({ schemaVersion: 1, domain: "ouro.bot" } as unknown as MailroomRegistry),
    })

    expect(readCoverage(app).status).toBe("could-not-verify")

    await app.stop()
  })

  // `ouro doctor` has no scheduled invocation on origin/main — it is on-demand
  // only. A doctor line alone would not have surfaced the 2026-07-24 gap for 23
  // hours, so detection has to push an event of its own.
  it("emits a distinct nerves alarm naming the absent key id", async () => {
    process.env.HOME = tempDir()
    const emitted = vi.spyOn(nervesRuntime, "emitNervesEvent")
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }, { agentId: "slugger", keyId: "mail_slugger-hey_6e7b4bfa34c0b826" }],
      }),
    })

    expect(emitted).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      component: "senses",
      event: "senses.mail_key_coverage_absent",
      meta: expect.objectContaining({
        agentName: "slugger",
        absentKeyIds: ["mail_slugger-hey_6e7b4bfa34c0b826"],
      }),
    }))

    await app.stop()
  })

  it("records every cycle's coverage verdict as a greppable event", async () => {
    process.env.HOME = tempDir()
    const emitted = vi.spyOn(nervesRuntime, "emitNervesEvent")
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }],
      }),
    })

    expect(emitted).toHaveBeenCalledWith(expect.objectContaining({
      component: "senses",
      event: "senses.mail_key_coverage_recorded",
      meta: expect.objectContaining({
        agentName: "slugger",
        status: "covered",
        declaredCount: 1,
        absentCount: 0,
      }),
    }))
    expect(emitted).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.mail_key_coverage_absent",
    }))

    await app.stop()
  })

  it("does not raise the absent alarm when coverage could not be verified", async () => {
    process.env.HOME = tempDir()
    const emitted = vi.spyOn(nervesRuntime, "emitNervesEvent")
    const app = await startHostedMailSense({
      vaultConfig: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_native: "PRIVATE" },
        },
      },
      readRegistry: async () => {
        throw new Error("mailroom registry blob not found")
      },
    })

    expect(emitted).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.mail_key_coverage_recorded",
      meta: expect.objectContaining({
        status: "could-not-verify",
        reason: "mailroom registry blob not found",
      }),
    }))
    expect(emitted).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.mail_key_coverage_absent",
    }))

    await app.stop()
  })

  it("re-reads coverage each scan cycle so a vault repair clears the alarm", async () => {
    process.env.HOME = tempDir()
    cacheRuntimeCredentialConfig("slugger", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: { mail_slugger_native: "PRIVATE" },
      },
    })
    let intervalCallback: (() => void) | undefined
    const app = await startMailSenseApp({
      agentName: "slugger",
      now: () => 1_777_000_000_000,
      refreshRuntime: async () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        config: {},
        revision: "test",
        updatedAt: new Date(0).toISOString(),
      }),
      resolveReader: () => ({
        ok: true,
        agentName: "slugger",
        config: {
          mailboxAddress: "slugger@ouro.bot",
          azureAccountUrl: "https://stourotest.blob.core.windows.net",
          privateKeys: { mail_slugger_native: "secret" },
        },
        store: hostedStore(),
        storeKind: "azure-blob",
        storeLabel: "https://stourotest.blob.core.windows.net/mailroom",
      }),
      readRegistry: async () => registryFixture({
        mailboxes: [{ agentId: "slugger", keyId: "mail_slugger_native" }, { agentId: "slugger", keyId: "mail_slugger-hey_6e7b4bfa34c0b826" }],
      }),
      startIngress: vi.fn(),
      setIntervalFn: (callback) => {
        intervalCallback = callback
        return "timer"
      },
      clearIntervalFn: vi.fn(),
    })

    expect(readCoverage(app).status).toBe("absent")

    cacheRuntimeCredentialConfig("slugger", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: {
          mail_slugger_native: "PRIVATE",
          "mail_slugger-hey_6e7b4bfa34c0b826": "RECOVERED",
        },
      },
    })
    const emitted = vi.spyOn(nervesRuntime, "emitNervesEvent")
    intervalCallback?.()
    await new Promise((resolve) => setImmediate(resolve))

    expect(readCoverage(app)).toEqual(expect.objectContaining({
      status: "covered",
      absentKeyIds: [],
    }))
    expect(emitted).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.mail_key_coverage_absent",
    }))

    await app.stop()
  })
})
