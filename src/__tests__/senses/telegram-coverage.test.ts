import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { createLogger } from "../../nerves"
import { TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH } from "../../senses/telegram-audit-ledger"

const mocks = vi.hoisted(() => ({
  getAgentRoot: vi.fn(),
  loadAgentConfig: vi.fn(() => ({ senses: { telegram: { enabled: true } } }) as any),
  readRuntimeCredentialConfig: vi.fn(),
  readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, config: {} })),
  openSanctuaryResidentAuthority: vi.fn(),
  runSenseTurn: vi.fn(),
  createTelegramBotApi: vi.fn(),
  createTelegramLongPoll: vi.fn(),
  sendTelegramText: vi.fn(),
  createSanctuaryToolContext: vi.fn(() => ({ sanctuary: true, agentRoot: "/bundles/sanctuary.ouro" })),
  createSanctuaryInteractiveControl: vi.fn(() => ({ start: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) })),
  runWithSanctuaryToolReceiptCollection: vi.fn(async (operation: () => Promise<unknown>, observer?: { toolResultDigests: string[] }) => {
    const result = await operation()
    return { result, toolResultDigests: [...(observer?.toolResultDigests ?? [])] }
  }),
  createTelegramApprovalRuntime: vi.fn(),
  sweepTelegramSystemFailsafes: vi.fn(),
  emitNervesEvent: vi.fn(),
}))

vi.mock("../../heart/identity", () => ({ getAgentRoot: mocks.getAgentRoot, getAgentName: () => "slugger", loadAgentConfig: mocks.loadAgentConfig }))
vi.mock("../../heart/runtime-credentials", () => ({ readRuntimeCredentialConfig: mocks.readRuntimeCredentialConfig, readMachineRuntimeCredentialConfig: mocks.readMachineRuntimeCredentialConfig }))
vi.mock("../../senses/sanctuary-authority-resident", () => ({ openSanctuaryResidentAuthority: mocks.openSanctuaryResidentAuthority }))
vi.mock("../../senses/shared-turn", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../senses/shared-turn")>(),
  runSenseTurn: mocks.runSenseTurn,
}))
vi.mock("../../senses/sanctuary-runtime", () => ({
  createSanctuaryToolContext: mocks.createSanctuaryToolContext,
  runWithSanctuaryToolReceiptCollection: mocks.runWithSanctuaryToolReceiptCollection,
}))
vi.mock("../../senses/sanctuary-interactive-control", () => ({ createSanctuaryInteractiveControl: mocks.createSanctuaryInteractiveControl }))
vi.mock("../../senses/telegram-approval-runtime", () => ({ createTelegramApprovalRuntime: mocks.createTelegramApprovalRuntime }))
vi.mock("../../senses/telegram-effect-adapter", async (importActual) => {
  const actual = await importActual<typeof import("../../senses/telegram-effect-adapter")>()
  mocks.sweepTelegramSystemFailsafes.mockImplementation(actual.sweepTelegramSystemFailsafes)
  return { ...actual, sweepTelegramSystemFailsafes: mocks.sweepTelegramSystemFailsafes }
})
vi.mock("../../nerves/runtime", () => ({ emitNervesEvent: mocks.emitNervesEvent }))
vi.mock("../../senses/telegram-client", async (importActual) => ({
  ...await importActual<typeof import("../../senses/telegram-client")>(),
  createTelegramBotApi: mocks.createTelegramBotApi,
  createTelegramLongPoll: mocks.createTelegramLongPoll,
  sendTelegramText: mocks.sendTelegramText,
}))

import { butlerOwnerSession, createSabQueueProtectiveStateVerifier } from "../../products/butler-telegram"
import {
  createTelegramSenseApp,
  loadTelegramSenseCredentials,
  migrateTelegramFriendIdentity,
  migrateTelegramSessionIdentity,
  parseTelegramSenseCredentials,
  readOrCreateTelegramIdentityKey,
  startTelegramSenseApp,
  sendTelegramAwaitFollowUp,
  sendTelegramExternalEventDecision,
  sendTelegramOwnerNotice,
  sendTelegramDelegatedAuditNotice,
  telegramAcceptanceAuditOwnerDigest,
} from "../../senses/telegram"
import { FileFriendStore } from "@ouro.bot/friends"
import { awaitingToolDefinitions } from "../../repertoire/tools-awaiting"
import { butlerTelegramAcceptance } from "../../products/butler-telegram-receipts"
import { telegramDroppedUpdateMac, telegramEvidenceDigest, telegramLifecycleMac } from "../../senses/telegram-evidence"
import { useButlerProduct } from "../test-helpers/butler-product"

const credentials = { botToken: "synthetic-test-token", authorizedUserId: "42", authorizedChatId: "43" }
const isolatedRoots: string[] = []
let isolatedRoot = ""

function defaultFixture() {
  let onMessage: ((message: any) => Promise<void>) | undefined
  let onUpdate: ((update: any) => Promise<boolean>) | undefined
  const poll = { pollOnce: vi.fn(), run: vi.fn(async () => undefined), stop: vi.fn() }
  const api = { request: vi.fn(), stop: vi.fn() }
  const transport = {
    sendApproval: vi.fn(), handleUpdate: vi.fn(async () => ({ handled: true })), reconcileExpired: vi.fn(),
    terminalizeRecovered: vi.fn(), listPendingDeliveries: vi.fn(() => []),
  }
  const runtime = {
    transport,
    coordinator: vi.fn(),
    legacySubjects: vi.fn(() => []),
    migrateIdentity: vi.fn(),
    recover: vi.fn(),
    close: vi.fn(),
  }
  mocks.createTelegramBotApi.mockReturnValue(api)
  mocks.createTelegramLongPoll.mockImplementation((options: any) => {
    onMessage = options.onMessage
    onUpdate = options.onUpdate
    return poll
  })
  mocks.createTelegramApprovalRuntime.mockReturnValue(runtime)
  mocks.sendTelegramText.mockResolvedValue([71])
  mocks.runSenseTurn.mockResolvedValue({ response: "fallback", deliveries: [], deliveryFailures: [], ponderDeferred: false })
  return { api, poll, runtime, transport, getOnMessage: () => onMessage!, getOnUpdate: () => onUpdate! }
}

beforeEach(() => {
  vi.clearAllMocks()
  isolatedRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-coverage-"))
  isolatedRoots.push(isolatedRoot)
  mocks.getAgentRoot.mockReturnValue(isolatedRoot)
  mocks.readRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {
    telegramBotToken: ` ${credentials.botToken} `,
    telegramAuthorizedUserId: " 42 ",
    telegramAuthorizedChatId: "43",
  } })
})

afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllEnvs()
  for (const root of isolatedRoots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})


/** What the effect adapter passes for the agent's own words: Markdown, the safe fallback, and the part kept whole. */
const MARKDOWN_SEND = { renderHtml: expect.any(Function), fallbackHtml: expect.any(Function), split: expect.any(Function) }

describe("Telegram sense coverage contracts", () => {
  useButlerProduct()

  const acceptanceEvent = (name = "senses.telegram_turn_start") => ({
    event: name,
    trace_id: "acceptance-trace",
    component: "senses",
    message: "scenario-bound Telegram event",
    meta: { scenarioHandleDigest: "a".repeat(64) },
  })

  const emitGlobal = (entry: ReturnType<typeof acceptanceEvent>) => {
    createLogger({ level: "info", sinks: [() => undefined], now: () => new Date("2026-08-20T20:00:00.000Z") }).info(entry)
  }

  it("uses verifier defaults and rejects an unsuccessful SAB response", async () => {
    expect(createSabQueueProtectiveStateVerifier()).toBeTypeOf("function")
    const verify = createSabQueueProtectiveStateVerifier({
      loadApiKey: async () => "secret",
      fetch: vi.fn(async () => ({ ok: false })) as never,
    })
    await expect(verify({ action: "sabnzbd.pause", actionReceipt: "r", transitionId: "t", critical: true, createdAt: "2026-01-01T00:00:00.000Z", expiresAt: "2099-01-01T00:00:00.000Z", verification: { verified: true, digest: "d", observedAt: "2026-01-01T00:00:00.000Z" } })).rejects.toThrow("request failed")
    const verifyWithClockDefault = createSabQueueProtectiveStateVerifier({
      loadApiKey: async () => "secret",
      fetch: vi.fn(async () => ({ ok: true, json: async () => ({ queue: { paused: false } }) })) as never,
    })
    await expect(verifyWithClockDefault({ action: "sabnzbd.pause", actionReceipt: "r", transitionId: "t", critical: true, createdAt: "2026-01-01T00:00:00.000Z", expiresAt: "2099-01-01T00:00:00.000Z", verification: { verified: true, digest: "d", observedAt: "2026-01-01T00:00:00.000Z" } })).resolves.toMatchObject({ verified: false, reference: expect.stringContaining("sabnzbd.queue.paused:") })
  })

  it("creates one durable mode-0600 identity key in a repaired mode-0700 directory and rejects corrupt or permissive keys", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-identity-"))
    try {
      const directory = path.join(root, "state", "senses", "telegram")
      fs.mkdirSync(directory, { recursive: true, mode: 0o755 })
      fs.chmodSync(directory, 0o755)
      const first = readOrCreateTelegramIdentityKey(root)
      expect(first).toMatch(/^[A-Za-z0-9_-]{43}$/u)
      expect(readOrCreateTelegramIdentityKey(root)).toBe(first)
      const keyPath = path.join(directory, "identity.key")
      expect(fs.statSync(directory).mode & 0o777).toBe(0o700)
      expect(fs.statSync(keyPath).mode & 0o777).toBe(0o600)
      fs.writeFileSync(keyPath, "invalid\n", { mode: 0o600 })
      expect(() => readOrCreateTelegramIdentityKey(root)).toThrow("identity key is invalid")
      fs.writeFileSync(keyPath, `${first}\n`, { mode: 0o600 })
      fs.chmodSync(keyPath, 0o644)
      expect(() => readOrCreateTelegramIdentityKey(root)).toThrow("permissions are invalid")
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("publishes a fully durable identity key atomically and never follows a Telegram-directory symlink", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-atomic-"))
    const symlinkRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-symlink-"))
    const symlinkTarget = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-target-"))
    try {
      const keyPath = path.join(root, "state", "senses", "telegram", "identity.key")
      expect(() => readOrCreateTelegramIdentityKey(root, {
        beforePublish: (temporaryPath, finalPath) => {
          expect(finalPath).toBe(keyPath)
          expect(fs.existsSync(finalPath)).toBe(false)
          expect(fs.statSync(temporaryPath).mode & 0o777).toBe(0o600)
          expect(fs.readFileSync(temporaryPath, "utf8")).toMatch(/^[A-Za-z0-9_-]{43}\n$/u)
          throw new Error("synthetic pre-publication crash")
        },
      })).toThrow("synthetic pre-publication crash")
      expect(fs.existsSync(keyPath)).toBe(false)
      expect(fs.readdirSync(path.dirname(keyPath))).toEqual([])

      const senses = path.join(symlinkRoot, "state", "senses")
      fs.mkdirSync(senses, { recursive: true })
      fs.symlinkSync(symlinkTarget, path.join(senses, "telegram"), "dir")
      expect(() => readOrCreateTelegramIdentityKey(symlinkRoot)).toThrow(/symbolic link|directory/u)
      expect(fs.readdirSync(symlinkTarget)).toEqual([])
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
      fs.rmSync(symlinkRoot, { recursive: true, force: true })
      fs.rmSync(symlinkTarget, { recursive: true, force: true })
    }
  })

  it("cleans unpublished identity-key temporaries and rejects non-directory or non-regular identity paths", () => {
    const temporaryRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-temp-cleanup-"))
    const linkFailureRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-link-failure-"))
    const fileRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-file-root-"))
    const keyDirectoryRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-directory-"))
    try {
      expect(() => readOrCreateTelegramIdentityKey(temporaryRoot, {
        afterCreateTemporary: () => { throw new Error("synthetic temporary failure") },
      })).toThrow("synthetic temporary failure")
      expect(fs.readdirSync(path.join(temporaryRoot, "state", "senses", "telegram"))).toEqual([])

      expect(() => readOrCreateTelegramIdentityKey(linkFailureRoot, {
        beforePublish: (temporaryPath) => { fs.unlinkSync(temporaryPath) },
      })).toThrow()

      const telegramFile = path.join(fileRoot, "state", "senses", "telegram")
      fs.mkdirSync(path.dirname(telegramFile), { recursive: true })
      fs.writeFileSync(telegramFile, "not a directory")
      expect(() => readOrCreateTelegramIdentityKey(fileRoot)).toThrow("not a directory")

      const keyDirectory = path.join(keyDirectoryRoot, "state", "senses", "telegram", "identity.key")
      fs.mkdirSync(keyDirectory, { recursive: true })
      expect(() => readOrCreateTelegramIdentityKey(keyDirectoryRoot)).toThrow("permissions are invalid")

      const permissionRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-directory-permission-"))
      try {
        expect(() => readOrCreateTelegramIdentityKey(permissionRoot, {
          afterOpenDirectory: (handle) => { fs.fchmodSync(handle, 0o755) },
        })).toThrow("directory permissions are invalid")
      } finally {
        fs.rmSync(permissionRoot, { recursive: true, force: true })
      }
    } finally {
      for (const root of [temporaryRoot, linkFailureRoot, fileRoot, keyDirectoryRoot]) {
        fs.rmSync(root, { recursive: true, force: true })
      }
    }
  })

  it("adopts a concurrently created identity key and propagates unrelated create failures", () => {
    const concurrentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-race-"))
    const failingRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-key-failure-"))
    const concurrentKey = "b".repeat(43)
    try {
      expect(readOrCreateTelegramIdentityKey(concurrentRoot, { beforeCreate: (keyPath) => {
        fs.writeFileSync(keyPath, `${concurrentKey}\n`, { flag: "wx", mode: 0o600 })
      } })).toBe(concurrentKey)
      expect(() => readOrCreateTelegramIdentityKey(failingRoot, { beforeCreate: (keyPath) => {
        fs.rmSync(path.dirname(keyPath), { recursive: true, force: true })
      } })).toThrow()
    } finally {
      fs.rmSync(concurrentRoot, { recursive: true, force: true })
      fs.rmSync(failingRoot, { recursive: true, force: true })
    }
  })

  it("migrates legacy Friend, session, pending, and return paths without retaining raw IDs", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-migration-"))
    const rawUser = "918273645012345678"
    const rawChat = "817263540123456789"
    const subject = `tg_${"a".repeat(43)}`
    const legacyFriend = `telegram-user:${rawUser}`
    const friendPath = path.join(root, "friends", "friend-1.json")
    fs.mkdirSync(path.dirname(friendPath), { recursive: true })
    fs.writeFileSync(friendPath, JSON.stringify({
      id: "friend-1", name: `Telegram user ${rawUser}`, role: "friend", trustLevel: "family",
      externalIds: [{ provider: "telegram-user", externalId: rawUser, linkedAt: "2026-01-01T00:00:00.000Z" }],
      tenantMemberships: [], toolPreferences: {}, notes: {}, createdAt: "2026-01-01T00:00:00.000Z", updatedAt: "2026-01-01T00:00:00.000Z", schemaVersion: 1,
    }))
    const session = path.join(root, "state", "sessions", legacyFriend, "telegram", `telegram_${rawChat}.json`)
    const pending = path.join(root, "state", "pending", legacyFriend, "telegram", `telegram:${rawChat}`)
    const returns = path.join(root, "state", "pending-returns", legacyFriend)
    fs.mkdirSync(path.dirname(session), { recursive: true })
    fs.writeFileSync(session, "{}")
    fs.mkdirSync(pending, { recursive: true })
    fs.mkdirSync(returns, { recursive: true })
    try {
      migrateTelegramSessionIdentity(root, rawUser, rawChat, subject)
      await migrateTelegramFriendIdentity(root, rawUser, subject)
      migrateTelegramSessionIdentity(root, rawUser, rawChat, subject)
      const allPaths: string[] = []
      const visit = (directory: string): void => {
        for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
          const entryPath = path.join(directory, entry.name)
          allPaths.push(entryPath)
          if (entry.isDirectory()) visit(entryPath)
        }
      }
      visit(root)
      expect(allPaths.join("\n")).not.toContain(rawUser)
      expect(allPaths.join("\n")).not.toContain(rawChat)
      const friend = fs.readFileSync(friendPath, "utf8")
      expect(friend).toContain(subject)
      expect(friend).not.toContain(rawUser)
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("fails closed on ambiguous legacy Friend and session migrations", async () => {
    const subject = `tg_${"c".repeat(43)}`
    const rawUser = "918273645012345678"
    const rawChat = "817263540123456789"
    const friendRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-friend-ambiguous-"))
    const sessionRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-session-ambiguous-"))
    try {
      fs.mkdirSync(path.join(friendRoot, "friends"), { recursive: true })
      const friend = (id: string, externalId: string, name: string) => ({
        id, name, role: "friend", trustLevel: "family", externalIds: [
          { provider: "telegram-user", externalId, linkedAt: "2026-01-01T00:00:00.000Z" },
          { provider: "local", externalId: "unrelated", linkedAt: "2026-01-01T00:00:00.000Z" },
        ], tenantMemberships: [], toolPreferences: {}, notes: {}, createdAt: "2026-01-01T00:00:00.000Z", updatedAt: "2026-01-01T00:00:00.000Z", schemaVersion: 1,
      })
      fs.writeFileSync(path.join(friendRoot, "friends", "legacy.json"), JSON.stringify(friend("legacy", rawUser, "Kept name")))
      fs.writeFileSync(path.join(friendRoot, "friends", "opaque.json"), JSON.stringify(friend("opaque", subject, "Opaque")))
      await expect(migrateTelegramFriendIdentity(friendRoot, rawUser, subject)).rejects.toThrow("ambiguous")

      const legacy = path.join(sessionRoot, "state", "sessions", `telegram-user:${rawUser}`)
      const opaque = path.join(sessionRoot, "state", "sessions", `telegram-user:${subject}`)
      fs.mkdirSync(legacy, { recursive: true })
      fs.mkdirSync(opaque, { recursive: true })
      expect(() => migrateTelegramSessionIdentity(sessionRoot, rawUser, rawChat, subject)).toThrow("ambiguous")
    } finally {
      fs.rmSync(friendRoot, { recursive: true, force: true })
      fs.rmSync(sessionRoot, { recursive: true, force: true })
    }
  })

  it("discovers and records one prior opaque subject after token rotation, and fails closed on ambiguity", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-subject-index-"))
    const ambiguousRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-subject-ambiguous-"))
    const legacySubject = `tg_${"l".repeat(43)}`
    const secondLegacySubject = `tg_${"m".repeat(43)}`
    const makeLegacySession = (agentRoot: string, candidate: string): void => {
      fs.mkdirSync(path.join(agentRoot, "state", "sessions", `telegram-user:${candidate}`), { recursive: true })
    }
    try {
      makeLegacySession(root, legacySubject)
      fs.mkdirSync(path.join(root, "state", "sessions", "unrelated"))
      fs.mkdirSync(path.join(root, "state", "sessions", "telegram-user:tg_short"))
      fs.writeFileSync(path.join(root, "state", "sessions", "unrelated.txt"), "ignored")
      mocks.getAgentRoot.mockReturnValue(root)
      const fixture = defaultFixture()
      const app = createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "k".repeat(43), approvalRuntime: fixture.runtime })
      await app.run()

      const migratedNames = fs.readdirSync(path.join(root, "state", "sessions"))
        .filter((name) => /^telegram-user:tg_[A-Za-z0-9_-]{43}$/u.test(name))
      expect(migratedNames).toHaveLength(1)
      expect(migratedNames[0]).toMatch(/^telegram-user:tg_[A-Za-z0-9_-]{43}$/u)
      expect(migratedNames[0]).not.toBe(`telegram-user:${legacySubject}`)
      const indexPath = path.join(root, "state", "senses", "telegram", "identity-subjects.json")
      const indexText = fs.readFileSync(indexPath, "utf8")
      expect(fs.statSync(indexPath).mode & 0o777).toBe(0o600)
      expect(indexText).toContain(legacySubject)
      expect(indexText).not.toContain(credentials.botToken)
      expect(indexText).not.toMatch(/"42"|"43"/u)
      expect(fixture.runtime.migrateIdentity).toHaveBeenCalledWith([legacySubject])

      makeLegacySession(ambiguousRoot, legacySubject)
      makeLegacySession(ambiguousRoot, secondLegacySubject)
      mocks.getAgentRoot.mockReturnValue(ambiguousRoot)
      const ambiguousFixture = defaultFixture()
      const ambiguous = createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "k".repeat(43), approvalRuntime: ambiguousFixture.runtime })
      await expect(ambiguous.run()).rejects.toThrow("ambiguous")
      expect(ambiguousFixture.runtime.migrateIdentity).not.toHaveBeenCalled()
      expect(fs.readdirSync(path.join(ambiguousRoot, "state", "sessions")).sort()).toEqual([
        `telegram-user:${legacySubject}`,
        `telegram-user:${secondLegacySubject}`,
      ].sort())
    } finally {
      mocks.getAgentRoot.mockReturnValue(isolatedRoot)
      fs.rmSync(root, { recursive: true, force: true })
      fs.rmSync(ambiguousRoot, { recursive: true, force: true })
    }
  })

  it("reads only canonical mode-0600 opaque subject indexes and rejects malformed or redirected indexes", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-subject-validation-"))
    const target = path.join(root, "redirected.json")
    try {
      mocks.getAgentRoot.mockReturnValue(root)
      const firstFixture = defaultFixture()
      await createTelegramSenseApp({
        agentName: "slugger", credentials, identityKey: "k".repeat(43), approvalRuntime: firstFixture.runtime,
      }).run()
      const indexPath = path.join(root, "state", "senses", "telegram", "identity-subjects.json")
      const canonical = JSON.parse(fs.readFileSync(indexPath, "utf8")) as { subject: string }
      const oldSessionRoot = path.join(root, "state", "sessions", `telegram-user:${canonical.subject}`)
      fs.mkdirSync(oldSessionRoot, { recursive: true })

      const validFixture = defaultFixture()
      await expect(createTelegramSenseApp({
        agentName: "slugger", credentials: { ...credentials, botToken: "rotated-again" }, identityKey: "k".repeat(43), approvalRuntime: validFixture.runtime,
      }).run()).resolves.toBeUndefined()
      const rotatedIndex = JSON.parse(fs.readFileSync(indexPath, "utf8")) as { subject: string; legacySubjects: string[] }
      expect(rotatedIndex.subject).not.toBe(canonical.subject)
      expect(rotatedIndex.legacySubjects).toContain(canonical.subject)
      expect(fs.existsSync(oldSessionRoot)).toBe(false)
      expect(fs.existsSync(path.join(root, "state", "sessions", `telegram-user:${rotatedIndex.subject}`))).toBe(true)
      expect(validFixture.runtime.migrateIdentity).toHaveBeenCalledWith([canonical.subject])

      const invalidRecords: unknown[] = [
        null,
        [],
        { version: 2, subject: canonical.subject, legacySubjects: [] },
        { version: 1, subject: "tg_wrong", legacySubjects: [] },
        { version: 1, subject: canonical.subject, legacySubjects: "not-an-array" },
        { version: 1, subject: canonical.subject, legacySubjects: [], extra: true },
        { version: 1, subject: canonical.subject, legacySubjects: [null] },
        { version: 1, subject: canonical.subject, legacySubjects: ["tg_short"] },
      ]
      for (const invalid of invalidRecords) {
        fs.writeFileSync(indexPath, `${JSON.stringify(invalid)}\n`, { mode: 0o600 })
        fs.chmodSync(indexPath, 0o600)
        const fixture = defaultFixture()
        await expect(createTelegramSenseApp({
          agentName: "slugger", credentials, identityKey: "k".repeat(43), approvalRuntime: fixture.runtime,
        }).run()).rejects.toThrow("identity subject index is invalid")
      }

      fs.writeFileSync(indexPath, `${JSON.stringify({ version: 1, subject: canonical.subject, legacySubjects: [] })}\n`)
      fs.chmodSync(indexPath, 0o644)
      await expect(createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "k".repeat(43) }).run())
        .rejects.toThrow("permissions are invalid")

      fs.rmSync(indexPath)
      fs.writeFileSync(target, "{}\n", { mode: 0o600 })
      fs.symlinkSync(target, indexPath)
      await expect(createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "k".repeat(43) }).run())
        .rejects.toThrow()
    } finally {
      mocks.getAgentRoot.mockReturnValue(isolatedRoot)
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("discovers a prior opaque subject from a canonical Friend record while ignoring unrelated entries", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-friend-subject-discovery-"))
    const legacySubject = `tg_${"f".repeat(43)}`
    try {
      const friendsRoot = path.join(root, "friends")
      fs.mkdirSync(path.join(friendsRoot, "ignored-directory"), { recursive: true })
      fs.writeFileSync(path.join(friendsRoot, "ignored.txt"), "ignored")
      fs.writeFileSync(path.join(friendsRoot, "legacy.json"), JSON.stringify({
        id: "legacy", name: `Telegram user ${legacySubject}`, role: "friend", trustLevel: "family",
        externalIds: [
          { provider: "local", externalId: "unrelated", linkedAt: "2026-01-01T00:00:00.000Z" },
          { provider: "telegram-user", externalId: legacySubject, linkedAt: "2026-01-01T00:00:00.000Z" },
        ],
        tenantMemberships: [], toolPreferences: {}, notes: {}, createdAt: "2026-01-01T00:00:00.000Z",
        updatedAt: "2026-01-01T00:00:00.000Z", schemaVersion: 1,
      }))
      mocks.getAgentRoot.mockReturnValue(root)
      const fixture = defaultFixture()
      await createTelegramSenseApp({
        agentName: "slugger", credentials, identityKey: "k".repeat(43), approvalRuntime: fixture.runtime,
      }).run()

      const friend = fs.readFileSync(path.join(friendsRoot, "legacy.json"), "utf8")
      expect(friend).not.toContain(legacySubject)
      expect(fixture.runtime.migrateIdentity).toHaveBeenCalledWith([legacySubject])
    } finally {
      mocks.getAgentRoot.mockReturnValue(isolatedRoot)
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("fails closed on unreadable legacy-subject roots and cleans an interrupted subject-index write", async () => {
    const sessionRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-subject-session-error-"))
    const friendsRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-subject-friend-error-"))
    const indexRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-subject-index-error-"))
    try {
      const sessionPath = path.join(sessionRoot, "state", "sessions")
      fs.mkdirSync(path.dirname(sessionPath), { recursive: true })
      fs.writeFileSync(sessionPath, "not a directory")
      mocks.getAgentRoot.mockReturnValue(sessionRoot)
      await expect(createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "k".repeat(43) }).run()).rejects.toThrow()

      const friendPath = path.join(friendsRoot, "friends")
      fs.writeFileSync(friendPath, "not a directory")
      mocks.getAgentRoot.mockReturnValue(friendsRoot)
      await expect(createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "k".repeat(43) }).run()).rejects.toThrow()

      mocks.getAgentRoot.mockReturnValue(indexRoot)
      await expect(createTelegramSenseApp({
        agentName: "slugger",
        credentials,
        identityKey: "k".repeat(43),
        subjectIndexHooks: { afterCreateTemporary: () => { throw new Error("synthetic index write failure") } },
      }).run()).rejects.toThrow("synthetic index write failure")
      expect(fs.readdirSync(path.join(indexRoot, "state", "senses", "telegram"))).toEqual([])
    } finally {
      mocks.getAgentRoot.mockReturnValue(isolatedRoot)
      for (const root of [sessionRoot, friendsRoot, indexRoot]) fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("fails closed on malformed Friend identity records during subject discovery", async () => {
    for (const [name, friend] of [
      ["record", { id: "malformed" }],
      ["external", { externalIds: [null] }],
    ] as const) {
      const root = fs.mkdtempSync(path.join(os.tmpdir(), `ouro-telegram-friend-${name}-`))
      try {
        fs.mkdirSync(path.join(root, "friends"), { recursive: true })
        fs.writeFileSync(path.join(root, "friends", "malformed.json"), JSON.stringify(friend))
        mocks.getAgentRoot.mockReturnValue(root)
        await expect(createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "k".repeat(43) }).run())
          .rejects.toThrow(/Friend/u)
      } finally {
        fs.rmSync(root, { recursive: true, force: true })
      }
    }
    mocks.getAgentRoot.mockReturnValue(isolatedRoot)
  })

  it("migrates a Friend already linked to both identities and rejects colliding session artifacts", async () => {
    const subject = `tg_${"d".repeat(43)}`
    const rawUser = "918273645012345678"
    const rawChat = "817263540123456789"
    const friendRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-friend-linked-"))
    const sessionFileRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-session-file-"))
    const pendingRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-pending-file-"))
    try {
      const friendPath = path.join(friendRoot, "friends", "linked.json")
      fs.mkdirSync(path.dirname(friendPath), { recursive: true })
      fs.writeFileSync(friendPath, JSON.stringify({
        id: "linked", name: "Kept name", role: "friend", trustLevel: "family",
        externalIds: [
          { provider: "telegram-user", externalId: rawUser, linkedAt: "2026-01-01T00:00:00.000Z" },
          { provider: "telegram-user", externalId: subject, linkedAt: "2026-01-01T00:00:00.000Z" },
          { provider: "local", externalId: "unrelated", linkedAt: "2026-01-01T00:00:00.000Z" },
        ], tenantMemberships: [], toolPreferences: {}, notes: {}, createdAt: "2026-01-01T00:00:00.000Z", updatedAt: "2026-01-01T00:00:00.000Z", schemaVersion: 1,
      }))
      await migrateTelegramFriendIdentity(friendRoot, rawUser, subject)
      expect(fs.readFileSync(friendPath, "utf8")).not.toContain(rawUser)

      const legacySessionDir = path.join(sessionFileRoot, "state", "sessions", `telegram-user:${rawUser}`, "telegram")
      fs.mkdirSync(legacySessionDir, { recursive: true })
      fs.writeFileSync(path.join(legacySessionDir, `telegram_${rawChat}.json`), "{}")
      fs.writeFileSync(path.join(legacySessionDir, `telegram_${subject}.json`), "{}")
      expect(() => migrateTelegramSessionIdentity(sessionFileRoot, rawUser, rawChat, subject)).toThrow("session file migration is ambiguous")

      const legacyPendingDir = path.join(pendingRoot, "state", "pending", `telegram-user:${rawUser}`, "telegram")
      fs.mkdirSync(path.join(legacyPendingDir, `telegram:${rawChat}`), { recursive: true })
      fs.mkdirSync(path.join(legacyPendingDir, `telegram:${subject}`), { recursive: true })
      expect(() => migrateTelegramSessionIdentity(pendingRoot, rawUser, rawChat, subject)).toThrow("pending identity migration is ambiguous")
    } finally {
      fs.rmSync(friendRoot, { recursive: true, force: true })
      fs.rmSync(sessionFileRoot, { recursive: true, force: true })
      fs.rmSync(pendingRoot, { recursive: true, force: true })
    }
  })

  it("parses trimmed credentials and rejects missing or non-canonical values without echoing secrets", () => {
    expect(parseTelegramSenseCredentials({
      telegramBotToken: ` ${credentials.botToken} `,
      telegramAuthorizedUserId: " 42 ",
      telegramAuthorizedChatId: "43",
    })).toEqual(credentials)
    for (const value of [undefined, null, "", "   "]) {
      expect(() => parseTelegramSenseCredentials({ telegramBotToken: value, telegramAuthorizedUserId: "42", telegramAuthorizedChatId: "43" })).toThrow("bot token is missing")
    }
    for (const id of ["0", "01", "-1", "1.5", "abc"]) {
      expect(() => parseTelegramSenseCredentials({ telegramBotToken: credentials.botToken, telegramAuthorizedUserId: id, telegramAuthorizedChatId: "43" })).toThrow("canonical positive decimal")
    }
    expect(() => createTelegramSenseApp({ agentName: "slugger", credentials, identityKey: "invalid" }))
      .toThrow("identity key is invalid")
  })

  it("constructs default API, stores, turn runner, tool context, approval runtime, and poll paths", async () => {
    const f = defaultFixture()
    const app = createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, productContext: { sanctuary: true, agentRoot: "/bundles/sanctuary.ouro" } as never })
    expect(mocks.createTelegramBotApi).toHaveBeenCalledWith({ token: credentials.botToken })
    expect(mocks.createTelegramApprovalRuntime).toHaveBeenCalledWith(expect.objectContaining({
      agentName: "sanctuary", api: f.api, authorizedUserId: "42", authorizedChatId: "43", toolContext: { sanctuary: true, agentRoot: "/bundles/sanctuary.ouro" },
    }))
    expect(mocks.createTelegramLongPoll).toHaveBeenCalledWith(expect.objectContaining({
      api: f.api, expectedUserId: "42", expectedChatId: "43",
    }))
    await app.run()
    expect(f.runtime.recover).toHaveBeenCalledBefore(f.transport.reconcileExpired)
    expect(f.transport.reconcileExpired).toHaveBeenCalledBefore(f.poll.run)
    await app.stop()
    expect(f.runtime.close).toHaveBeenCalledOnce()
  })

  it("keeps unrelated global log volume out of the dedicated scenario-bound Telegram ledger", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-filter-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey: "k".repeat(43),
      acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }),
    })
    const ledgerPath = path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH)
    try {
      for (let index = 0; index < 1_000; index += 1) emitGlobal({ ...acceptanceEvent("daemon.unrelated_noise"), meta: { index } })
      expect(fs.readFileSync(ledgerPath, "utf8")).toBe("")
      const requiredEvents = [
        "approval.acceptance_continuation_transition", "approval.acceptance_transition", "senses.sanctuary_health_delivered", "senses.sanctuary_read_receipt",
        "senses.telegram_approved_tool_end", "senses.telegram_approved_tool_error", "senses.telegram_approved_tool_start",
        "senses.telegram_turn_end", "senses.telegram_turn_error", "senses.telegram_turn_start",
        "telegram.approval_prompt_terminalized", "telegram.callback_settled", "telegram.update_dropped",
      ]
      emitGlobal(acceptanceEvent())
      expect(fs.readFileSync(ledgerPath, "utf8")).toBe("")
      const owner = telegramAcceptanceAuditOwnerDigest("k".repeat(43), "sanctuary", root)
      for (const name of requiredEvents) emitGlobal({ ...acceptanceEvent(name), meta: { scenarioHandleDigest: "a".repeat(64), acceptanceAuditOwnerDigest: owner } })
      expect(fs.readFileSync(ledgerPath, "utf8").trim().split("\n")).toHaveLength(requiredEvents.length)
      await app.stop()
      expect(f.api.stop).toHaveBeenCalledOnce()
    } finally {
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  it("rolls back the audit lease after a corrupt-offset constructor failure and retry", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-constructor-"))
    mocks.getAgentRoot.mockReturnValue(root)
    defaultFixture()
    mocks.createTelegramLongPoll.mockImplementationOnce(() => { throw new Error("Telegram offset state is corrupt") })
    expect(() => createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, identityKey: "k".repeat(43), acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }) })).toThrow("Telegram offset state is corrupt")
    const ledgerPath = path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH)
    emitGlobal(acceptanceEvent())
    expect(fs.readFileSync(ledgerPath, "utf8")).toBe("")

    const retry = defaultFixture()
    const app = createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, identityKey: "k".repeat(43), acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }) })
    await app.stop()
    const stopped = fs.readFileSync(ledgerPath, "utf8")
    emitGlobal(acceptanceEvent())
    expect(fs.readFileSync(ledgerPath, "utf8")).toBe(stopped)
    expect(retry.api.stop).toHaveBeenCalledOnce()
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("releases the audit sink in finally while preserving a primary stop failure", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-stop-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const primary = new Error("approval runtime close failed")
    f.runtime.close.mockImplementationOnce(() => { throw primary })
    const app = createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, identityKey: "k".repeat(43), acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }) })
    await expect(app.stop()).rejects.toBe(primary)
    const ledgerPath = path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH)
    const stopped = fs.readFileSync(ledgerPath, "utf8")
    emitGlobal(acceptanceEvent())
    expect(fs.readFileSync(ledgerPath, "utf8")).toBe(stopped)
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("unregisters a failed-integrity audit lease so a repaired retry can start cleanly", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-integrity-"))
    mocks.getAgentRoot.mockReturnValue(root)
    defaultFixture()
    const app = createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, identityKey: "k".repeat(43), acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }) })
    const ledgerPath = path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH)
    const headPath = path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH)
    fs.writeFileSync(headPath, "{}\n")
    await expect(app.stop()).rejects.toThrow("Telegram sense cleanup failed")
    fs.rmSync(ledgerPath, { force: true })
    fs.rmSync(headPath, { force: true })

    defaultFixture()
    const repaired = createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, identityKey: "k".repeat(43), acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }) })
    await expect(repaired.stop()).resolves.toBeUndefined()
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("supplies an empty tool context when it is given no product context", () => {
    const f = defaultFixture()
    createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials })
    expect(mocks.createTelegramApprovalRuntime).toHaveBeenCalledWith(expect.objectContaining({ api: f.api, toolContext: {} }))
  })

  it("starts a non-Sanctuary Telegram agent without constructing Sanctuary runtime state", async () => {
    const f = defaultFixture()
    createTelegramSenseApp({ agentName: "slugger", credentials })

    expect(mocks.createSanctuaryToolContext).not.toHaveBeenCalled()
    expect(mocks.createTelegramApprovalRuntime).not.toHaveBeenCalled()
    await f.getOnMessage()({ updateId: 1, messageId: "2", text: "hello" })
    const turnOptions = mocks.runSenseTurn.mock.calls[0]![0]
    // Only the chat actions every Telegram turn gets; no Sanctuary runtime state.
    expect(turnOptions.toolContext).toEqual({ chatActions: { react: expect.any(Function), setReplyTarget: expect.any(Function), sendFile: expect.any(Function) } })
    expect(turnOptions).not.toHaveProperty("approvalCoordinatorFactory")
    expect(mocks.sendTelegramText).toHaveBeenCalledExactlyOnceWith(f.api, "43", "fallback", {
      ...MARKDOWN_SEND,
    })
  })

  it("emits scenario-bound hashed turn lifecycle coordinates without raw transport identity", async () => {
    const f = defaultFixture()
    createTelegramSenseApp({
      agentName: "slugger",
      credentials,
      identityKey: "k".repeat(43),
      acceptanceMarker: () => ({ schemaVersion: "sanctuary-acceptance-marker-v1", label: "unit-16d-whats-up", scenarioHandleDigest: "a".repeat(64), startedAt: "2026-08-20T00:00:00.000Z" }),
      acceptanceEvidence: { ...butlerTelegramAcceptance, recordTurn: async () => undefined },
    })
    await f.getOnMessage()({ updateId: 918273645, messageId: "817263540", userId: "42", chatId: "43", text: "restart calibre-web" })
    const lifecycle = mocks.emitNervesEvent.mock.calls.map(([entry]) => entry).filter((entry) => entry.event === "senses.telegram_turn_start" || entry.event === "senses.telegram_turn_end")
    expect(lifecycle).toHaveLength(2)
    const [start, end] = lifecycle
    const coordinates = ["scenarioHandleDigest", "turnDigest", "updateDigest", "subject", "identityDigest", "sessionDigest", "argumentDigest"]
    for (const key of coordinates) expect(end.meta[key]).toBe(start.meta[key])
    expect(start.meta).toMatchObject({ scenarioHandleDigest: "a".repeat(64), subject: expect.stringMatching(/^tg_[A-Za-z0-9_-]{43}$/u) })
    expect(start.meta.lifecycleAt).toEqual(expect.any(Number))
    expect(end.meta.lifecycleAt).toEqual(expect.any(Number))
    expect(end.meta.lifecycleAt).toBeGreaterThan(start.meta.lifecycleAt)
    for (const key of ["turnDigest", "updateDigest", "identityDigest", "sessionDigest", "argumentDigest"]) expect(start.meta[key]).toMatch(/^[0-9a-f]{64}$/u)
    expect(end.meta).toMatchObject({ outcome: "success", errorDigest: null, deliveryCount: 1 })
    expect(JSON.stringify(lifecycle)).not.toMatch(/918273645|817263540|"42"|"43"/u)
    // The product signs this run as v4, so the harness that checks it expects v4 on every event.
    for (const entry of lifecycle) expect(entry.meta.lifecycleMac).toBe(telegramLifecycleMac("k".repeat(43), "v4", entry.event, entry.meta))
    expect(start.meta.turnDigest).toBe(telegramEvidenceDigest("k".repeat(43), "v4", "turn", ["918273645", "817263540"].join("\0")))
    const longPollOptions = mocks.createTelegramLongPoll.mock.calls.at(-1)![0]
    const droppedMeta = longPollOptions.acceptanceEventMeta({ update_id: 123456789, message: { message_id: 987654321, from: { id: 99 }, chat: { id: 99, type: "private" }, text: "unauthorized" } }, true)
    expect(droppedMeta).toEqual({
      scenarioHandleDigest: "a".repeat(64),
      updateDigest: expect.stringMatching(/^[0-9a-f]{64}$/u),
      senderIdentityDigest: expect.stringMatching(/^[0-9a-f]{64}$/u),
      authorizedIdentityDigest: expect.stringMatching(/^[0-9a-f]{64}$/u),
      senderDistinct: true,
      nextOffsetDigest: expect.stringMatching(/^[0-9a-f]{64}$/u),
      dropMac: expect.stringMatching(/^[0-9a-f]{64}$/u),
    })
    const { dropMac, ...binding } = droppedMeta
    expect(dropMac).toBe(telegramDroppedUpdateMac("k".repeat(43), "v4", binding))
    expect(droppedMeta.updateDigest).toBe(telegramEvidenceDigest("k".repeat(43), "v4", "update", ["123456789", "987654321"].join("\0")))
    expect(droppedMeta.senderIdentityDigest).not.toBe(droppedMeta.authorizedIdentityDigest)
    expect(JSON.stringify(droppedMeta)).not.toMatch(/123456789|987654321|"99"/u)
    const authorizedWrongChat = longPollOptions.acceptanceEventMeta({ update_id: 123456790, message: { message_id: 987654322, from: { id: 42 }, chat: { id: 99, type: "private" }, text: "wrong chat" } }, false)
    expect(authorizedWrongChat).toMatchObject({ senderDistinct: false })
    expect(authorizedWrongChat.senderIdentityDigest).toBe(authorizedWrongChat.authorizedIdentityDigest)
  })

  it("signs a dropped update as v3 when the product has no Telegram rules of its own", () => {
    defaultFixture()
    createTelegramSenseApp({
      agentName: "slugger",
      credentials,
      identityKey: "k".repeat(43),
      acceptanceMarker: () => ({ label: "unit-16d-whats-up", scenarioHandleDigest: "a".repeat(64) }),
    })
    const longPollOptions = mocks.createTelegramLongPoll.mock.calls.at(-1)![0]
    const { dropMac, ...binding } = longPollOptions.acceptanceEventMeta({ update_id: 5, message: { message_id: 6, from: { id: 99 }, chat: { id: 99, type: "private" }, text: "unauthorized" } }, true)
    expect(dropMac).toBe(telegramDroppedUpdateMac("k".repeat(43), "v3", binding))
    expect(binding.updateDigest).toBe(telegramEvidenceDigest("k".repeat(43), "v3", "update", ["5", "6"].join("\0")))
  })

  it("uses one deterministic domain-safe opaque subject for turn, friend, identity, and log surfaces", async () => {
    const privateCredentials = {
      botToken: "privacy-test-bot-token",
      authorizedUserId: "918273645012345678",
      authorizedChatId: "817263540123456789",
    }
    const capture = async (input: typeof privateCredentials) => {
      const f = defaultFixture()
      createTelegramSenseApp({ agentName: "slugger", credentials: input })
      await f.getOnMessage()({
        updateId: 716253401234567891,
        messageId: "615243019876543219",
        userId: input.authorizedUserId,
        chatId: input.authorizedChatId,
        text: "privacy check",
      })
      return mocks.runSenseTurn.mock.calls.at(-1)![0]
    }

    const first = await capture(privateCredentials)
    const repeated = await capture(privateCredentials)
    const otherToken = await capture({ ...privateCredentials, botToken: "different-privacy-test-bot-token" })
    const otherUser = await capture({ ...privateCredentials, authorizedUserId: "918273645012345679" })
    const otherChat = await capture({ ...privateCredentials, authorizedChatId: "817263540123456790" })
    const subject = first.identity.externalId as string

    expect(subject).toMatch(/^tg_[A-Za-z0-9_-]{43}$/u)
    expect(repeated.identity.externalId).toBe(subject)
    expect(otherToken.identity.externalId).not.toBe(subject)
    expect(otherUser.identity.externalId).not.toBe(subject)
    expect(otherChat.identity.externalId).not.toBe(subject)
    expect(first).toMatchObject({
      sessionKey: `telegram:${subject}`,
      friendId: `telegram-user:${subject}`,
      identity: {
        provider: "telegram-user",
        externalId: subject,
        displayName: `Telegram user ${subject}`,
      },
    })
    expect(mocks.createTelegramLongPoll).toHaveBeenCalledWith(expect.objectContaining({
      expectedUserId: privateCredentials.authorizedUserId,
      expectedChatId: privateCredentials.authorizedChatId,
    }))
    expect(mocks.sendTelegramText).toHaveBeenCalledWith(
      expect.anything(),
      privateCredentials.authorizedChatId,
      "fallback",
      { ...MARKDOWN_SEND },
    )

    const privateSurfaces = JSON.stringify({ turn: first, logs: mocks.emitNervesEvent.mock.calls })
    for (const rawId of [
      privateCredentials.authorizedUserId,
      privateCredentials.authorizedChatId,
      "716253401234567891",
      "615243019876543219",
    ]) {
      expect(privateSurfaces).not.toContain(rawId)
    }
    expect(mocks.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      meta: expect.objectContaining({ subject }),
    }))
  })

  it("fails closed before a turn or delivery when the acceptance audit becomes corrupt", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-effect-fence-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey: "k".repeat(43),
      acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }),
    })
    fs.writeFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_HEAD_RELATIVE_PATH), "{}\n")

    await expect(f.getOnMessage()({ updateId: 1, messageId: "2", userId: "42", chatId: "43", text: "status" }))
      .rejects.toThrow("audit head")
    expect(mocks.runSenseTurn).not.toHaveBeenCalled()
    expect(mocks.sendTelegramText).not.toHaveBeenCalled()
    await expect(app.stop()).rejects.toThrow("Telegram sense cleanup failed")
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("poisons the audit lease when the active scenario changes during model delivery", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-model-drift-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const identityKey = "k".repeat(43)
    const originalScenario = "a".repeat(64)
    let activeScenario = originalScenario
    const owner = telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", root)
    mocks.runSenseTurn.mockImplementationOnce(async (turn: any) => {
      activeScenario = "b".repeat(64)
      emitGlobal({ ...acceptanceEvent("senses.telegram_turn_start"), meta: { scenarioHandleDigest: originalScenario, acceptanceAuditOwnerDigest: owner } })
      await turn.deliverySink.onDelivery({ kind: "settle", text: "must not escape" })
      return { response: "must not escape", deliveries: [], deliveryFailures: [], ponderDeferred: false }
    })
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey,
      acceptanceMarker: () => ({ scenarioHandleDigest: activeScenario }),
    })

    await expect(f.getOnMessage()({ updateId: 1, messageId: "2", userId: "42", chatId: "43", text: "hello" }))
      .rejects.toThrow("scenario")
    expect(mocks.sendTelegramText).not.toHaveBeenCalled()
    await app.stop().catch(() => undefined)
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("poisons the audit lease when the active scenario changes during tool receipt collection", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-tool-drift-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const identityKey = "k".repeat(43)
    const originalScenario = "a".repeat(64)
    let activeScenario = originalScenario
    const owner = telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", root)
    mocks.runWithSanctuaryToolReceiptCollection.mockImplementationOnce(async (operation: () => Promise<unknown>) => {
      const result = await operation()
      activeScenario = "b".repeat(64)
      emitGlobal({ ...acceptanceEvent("approval.acceptance_transition"), meta: { scenarioHandleDigest: originalScenario, acceptanceAuditOwnerDigest: owner } })
      return { result, toolResultDigests: [] }
    })
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey,
      acceptanceMarker: () => ({ scenarioHandleDigest: activeScenario }),
    })

    await expect(f.getOnMessage()({ updateId: 1, messageId: "2", userId: "42", chatId: "43", text: "hello" }))
      .rejects.toThrow("scenario")
    expect(mocks.sendTelegramText).not.toHaveBeenCalled()
    await app.stop().catch(() => undefined)
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("poisons the audit lease when the active scenario changes during callback handling", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-callback-drift-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const identityKey = "k".repeat(43)
    const originalScenario = "a".repeat(64)
    let activeScenario = originalScenario
    const owner = telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", root)
    f.transport.handleUpdate.mockImplementationOnce(async () => {
      activeScenario = "b".repeat(64)
      emitGlobal({ ...acceptanceEvent("telegram.callback_settled"), meta: { scenarioHandleDigest: originalScenario, acceptanceAuditOwnerDigest: owner } })
      return { handled: true }
    })
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey,
      acceptanceMarker: () => ({ scenarioHandleDigest: activeScenario }),
    })

    await expect(f.getOnUpdate()({ callback_query: { id: "query" } })).rejects.toThrow("scenario")
    await expect(app.sendProactive("must not escape")).rejects.toThrow("scenario")
    expect(mocks.sendTelegramText).not.toHaveBeenCalled()
    await app.stop().catch(() => undefined)
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("fails closed before a turn or delivery when the acceptance audit has no reserved capacity", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-exhausted-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey: "k".repeat(43),
      acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }),
      _acceptanceAuditMaxBytes: 1,
    })

    await expect(f.getOnMessage()({ updateId: 1, messageId: "2", userId: "42", chatId: "43", text: "status" }))
      .rejects.toThrow(/exceeds its bound|reserved capacity/u)
    expect(mocks.runSenseTurn).not.toHaveBeenCalled()
    expect(mocks.sendTelegramText).not.toHaveBeenCalled()
    await expect(app.stop()).rejects.toThrow(/reserved capacity|cleanup failed/u)
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("reserves audit capacity before real poll inbox and offset mutations", async () => {
    const { createTelegramLongPoll } = await vi.importActual<typeof import("../../senses/telegram-client")>("../../senses/telegram-client")
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-poll-capacity-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const identityKey = "k".repeat(43)
    const scenarioHandleDigest = "a".repeat(64)
    const offsetStore = { load: vi.fn(() => 0), save: vi.fn() }
    const inboxStore = {
      load: vi.fn(() => []), loadPending: vi.fn(() => []), loadIndeterminate: vi.fn(() => []),
      quarantineStranded: vi.fn(() => []), acknowledgeIndeterminateWarning: vi.fn(() => true),
      capture: vi.fn(() => true), claim: vi.fn(() => true), complete: vi.fn(),
    }
    const owner = telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", root)
    const api = {
      request: vi.fn(async (method: string) => {
        if (method === "getUpdates") {
          emitGlobal({
            ...acceptanceEvent(),
            message: "x".repeat(512),
            meta: { scenarioHandleDigest, acceptanceAuditOwnerDigest: owner },
          })
          return [{ update_id: 7, message: { message_id: 8, from: { id: 42 }, chat: { id: 43, type: "private" }, text: "status" } }]
        }
        return { message_id: 71 }
      }),
      stop: vi.fn(),
    }
    mocks.createTelegramBotApi.mockReturnValue(api)
    mocks.createTelegramLongPoll.mockImplementationOnce(createTelegramLongPoll)
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials, identityKey, offsetStore, inboxStore,
      acceptanceMarker: () => ({ scenarioHandleDigest }),
      _acceptanceAuditMaxBytes: 8 * (64 * 1024 + 1) + 256,
    })

    await expect(app.run()).rejects.toThrow("reserved capacity")
    expect(offsetStore.save).not.toHaveBeenCalled()
    expect(inboxStore.capture).not.toHaveBeenCalled()
    expect(inboxStore.claim).not.toHaveBeenCalled()
    expect(inboxStore.complete).not.toHaveBeenCalled()
    await app.stop().catch(() => undefined)
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("drops unauthorized callbacks before approval transport or acceptance-audit mutation", async () => {
    const { createTelegramLongPoll } = await vi.importActual<typeof import("../../senses/telegram-client")>("../../senses/telegram-client")
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-offset-atomic-"))
    mocks.getAgentRoot.mockReturnValue(root)
    const identityKey = "k".repeat(43)
    const scenarioHandleDigest = "a".repeat(64)
    const owner = telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", root)
    let offset = 0
    const offsetStore = { load: () => offset, save: (value: number) => { offset = value } }
    const update = { update_id: 7, callback_query: { id: "foreign", from: { id: 99 }, data: "ignored", message: { message_id: 8, chat: { id: 99 } } } }

    const firstFixture = defaultFixture()
    firstFixture.api.request.mockResolvedValue([update])
    firstFixture.transport.handleUpdate.mockImplementationOnce(async () => {
      fs.appendFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "tampered-after-preflight\n")
      emitGlobal({ ...acceptanceEvent("telegram.callback_settled"), meta: { scenarioHandleDigest, acceptanceAuditOwnerDigest: owner } })
      return { handled: true }
    })
    let firstPoll: ReturnType<typeof createTelegramLongPoll> | undefined
    mocks.createTelegramLongPoll.mockImplementationOnce((options: any) => {
      firstPoll = createTelegramLongPoll(options)
      return firstPoll
    })
    const firstApp = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary", credentials, identityKey, offsetStore,
      acceptanceMarker: () => ({ scenarioHandleDigest }),
    })

    await expect(firstPoll!.pollOnce()).resolves.toBe(8)
    expect(offset).toBe(8)
    expect(firstFixture.transport.handleUpdate).not.toHaveBeenCalled()
    await firstApp.stop()
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("routes scenario audit events only to the exact owning app root", async () => {
    const firstRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-root-a-"))
    const secondRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-audit-root-b-"))
    const identityKey = "k".repeat(43)
    mocks.getAgentRoot.mockReturnValueOnce(firstRoot).mockReturnValueOnce(secondRoot)
    defaultFixture()
    const first = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey,
      acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }),
    })
    defaultFixture()
    const secondScenario = "b".repeat(64)
    const second = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials,
      identityKey,
      acceptanceMarker: () => ({ scenarioHandleDigest: secondScenario }),
    })
    const firstOwner = telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", firstRoot)
    emitGlobal({ ...acceptanceEvent(), meta: { scenarioHandleDigest: "a".repeat(64), acceptanceAuditOwnerDigest: firstOwner } })

    const firstLedger = fs.readFileSync(path.join(firstRoot, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8").trim().split("\n").filter(Boolean)
    const secondLedger = fs.readFileSync(path.join(secondRoot, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8").trim().split("\n").filter(Boolean)
    expect(firstLedger).toHaveLength(1)
    expect(secondLedger).toHaveLength(0)
    const secondOwner = telegramAcceptanceAuditOwnerDigest(identityKey, "sanctuary", secondRoot)
    emitGlobal({ ...acceptanceEvent(), meta: { scenarioHandleDigest: secondScenario, acceptanceAuditOwnerDigest: secondOwner } })
    expect(fs.readFileSync(path.join(firstRoot, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8").trim().split("\n").filter(Boolean)).toHaveLength(1)
    expect(fs.readFileSync(path.join(secondRoot, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8").trim().split("\n").filter(Boolean)).toHaveLength(1)
    await first.stop()
    await second.stop()
    fs.rmSync(firstRoot, { recursive: true, force: true })
    fs.rmSync(secondRoot, { recursive: true, force: true })
  })

  it("attempts every stop cleanup and aggregates failures in deterministic order", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-stop-aggregate-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    const f = defaultFixture()
    const stopFailure = new Error("poll stop failed")
    const apiFailure = new Error("api stop failed")
    const runtimeFailure = new Error("runtime close failed")
    f.poll.stop.mockImplementationOnce(() => { throw stopFailure })
    f.api.stop.mockImplementationOnce(() => { throw apiFailure })
    f.runtime.close.mockImplementationOnce(() => { throw runtimeFailure })
    const app = createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, identityKey: "k".repeat(43) })

    const error = await app.stop().catch((caught) => caught)
    expect(error).toBeInstanceOf(AggregateError)
    expect((error as AggregateError).errors).toEqual([stopFailure, apiFailure, runtimeFailure])
    expect(f.api.stop).toHaveBeenCalledOnce()
    expect(f.runtime.close).toHaveBeenCalledOnce()
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("aggregates constructor and audit-release failures without leaving the sink registered", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-constructor-aggregate-"))
    mocks.getAgentRoot.mockReturnValueOnce(root)
    defaultFixture()
    const primary = new Error("poll constructor failed")
    const release = new Error("audit release failed")
    mocks.createTelegramLongPoll.mockImplementationOnce(() => { throw primary })

    let caught: unknown
    try {
      createTelegramSenseApp({
        ownerSession: butlerOwnerSession,
        agentName: "sanctuary",
        credentials,
        identityKey: "k".repeat(43),
        acceptanceMarker: () => ({ scenarioHandleDigest: "a".repeat(64) }),
        _acceptanceAuditReleaseHook: () => { throw release },
      })
    } catch (error) {
      caught = error
    }
    expect(caught).toBeInstanceOf(AggregateError)
    expect((caught as AggregateError).errors).toEqual([primary, release])
    const before = fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8")
    emitGlobal(acceptanceEvent())
    expect(fs.readFileSync(path.join(root, TELEGRAM_ACCEPTANCE_AUDIT_RELATIVE_PATH), "utf8")).toBe(before)
    fs.rmSync(root, { recursive: true, force: true })
  })

  it("passes default tool and approval context, then sends a response only when no streamed delivery occurred", async () => {
    const f = defaultFixture()
    createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, productContext: { sanctuary: true, agentRoot: "/bundles/sanctuary.ouro" } as never })
    await f.getOnMessage()({ updateId: 1, messageId: "2", text: "hello" })
    expect(mocks.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
      toolContext: { sanctuary: true, agentRoot: "/bundles/sanctuary.ouro", chatActions: { react: expect.any(Function), setReplyTarget: expect.any(Function), sendFile: expect.any(Function) } },
      approvalCoordinatorFactory: f.runtime.coordinator,
    }))
    expect(mocks.sendTelegramText).toHaveBeenCalledExactlyOnceWith(f.api, "43", "fallback", {
      ...MARKDOWN_SEND,
    })

    mocks.sendTelegramText.mockClear()
    mocks.runSenseTurn.mockImplementationOnce(async (options: any) => {
      await options.deliverySink.onDelivery({ text: "streamed" })
      return { response: "also returned", deliveries: [], deliveryFailures: [], ponderDeferred: false }
    })
    await f.getOnMessage()({ updateId: 2, messageId: "3", text: "again" })
    expect(mocks.sendTelegramText).toHaveBeenCalledExactlyOnceWith(f.api, "43", "streamed", {
      ...MARKDOWN_SEND,
    })

    mocks.sendTelegramText.mockClear()
    mocks.runSenseTurn.mockResolvedValueOnce({ response: "   ", deliveries: [], deliveryFailures: [], ponderDeferred: false })
    await f.getOnMessage()({ updateId: 3, messageId: "4", text: "quiet" })
    expect(mocks.sendTelegramText).not.toHaveBeenCalled()

    mocks.runSenseTurn.mockResolvedValueOnce({ response: "(agent responded but response was empty)", deliveries: [], deliveryFailures: [], ponderDeferred: false })
    await f.getOnMessage()({ updateId: 4, messageId: "5", text: "still quiet" })
    expect(mocks.sendTelegramText).not.toHaveBeenCalled()
  })

  it("retries a failed terminal response without inventing a causal session event", async () => {
    const f = defaultFixture()
    const failure = { kind: "text" as const, text: "unbound final", error: "send failed before acceptance" }
    mocks.sendTelegramText.mockRejectedValueOnce(new Error(failure.error)).mockResolvedValueOnce([72])
    mocks.runSenseTurn.mockImplementationOnce(async (options: any) => {
      await expect(options.deliverySink.onDelivery({ kind: "text", text: failure.text })).rejects.toThrow(failure.error)
      return { response: failure.text, deliveries: [], deliveryFailures: [failure], responseDeliveryFailure: failure, ponderDeferred: false }
    })
    createTelegramSenseApp({ agentName: "slugger", credentials })

    await f.getOnMessage()({ updateId: 5, messageId: "6", text: "hello" })

    expect(mocks.sendTelegramText).toHaveBeenCalledTimes(2)
    expect(mocks.sendTelegramText).toHaveBeenNthCalledWith(1, f.api, "43", failure.text, { ...MARKDOWN_SEND })
    expect(mocks.sendTelegramText).toHaveBeenNthCalledWith(2, f.api, "43", failure.text, { ...MARKDOWN_SEND })
    expect(mocks.emitNervesEvent.mock.calls.findLast(([entry]) => entry.event === "senses.telegram_turn_end")?.[0].meta).toMatchObject({ deliveryCount: 1 })
  })

  it.each([new Error("turn failed"), "primitive failure"])("records turn failure and sends one fixed safe response", async (failure) => {
    const f = defaultFixture()
    mocks.runSenseTurn.mockRejectedValueOnce(failure)
    createTelegramSenseApp({ agentName: "slugger", credentials })
    await f.getOnMessage()({ updateId: 1, messageId: "2", text: "hello" })
    expect(mocks.sendTelegramText).toHaveBeenCalledWith(f.api, "43", "I couldn't complete that turn. The failure was recorded; please try again.", {
      ...MARKDOWN_SEND,
    })
  })

  it("redacts transport secrets and raw Telegram identifiers from logged failures", async () => {
    const privateCredentials = {
      botToken: "private-error-bot-token",
      authorizedUserId: "908172635401234567",
      authorizedChatId: "807162534012345678",
    }
    const updateId = 7061524301
    const messageId = "605142309876543210"
    const f = defaultFixture()
    mocks.runSenseTurn.mockRejectedValueOnce(new Error([
      privateCredentials.botToken,
      privateCredentials.authorizedUserId,
      privateCredentials.authorizedChatId,
      updateId,
      messageId,
    ].join("/")))
    createTelegramSenseApp({ agentName: "slugger", credentials: privateCredentials })

    await f.getOnMessage()({ updateId, messageId, text: "fail privately" })

    const logged = JSON.stringify(mocks.emitNervesEvent.mock.calls)
    for (const privateValue of [
      privateCredentials.botToken,
      privateCredentials.authorizedUserId,
      privateCredentials.authorizedChatId,
      String(updateId),
      messageId,
    ]) {
      expect(logged).not.toContain(privateValue)
    }
    expect(logged).toContain("[redacted]")
  })

  it("redacts tokenless gateway failures without treating an absent token as a secret", async () => {
    const f = defaultFixture()
    f.transport.reconcileExpired.mockRejectedValue(new Error("private owner 908172635401234567"))
    const app = createTelegramSenseApp({
      ownerSession: butlerOwnerSession,
      agentName: "sanctuary",
      credentials: { botId: "777", authorizedUserId: "908172635401234567", authorizedChatId: "908172635401234567" },
      authorityTransport: {
        api: f.api, settleTransport: vi.fn(), downloadFile: vi.fn(), metadataForUpdate: vi.fn(),
        admitChat: vi.fn(), revokeChat: vi.fn(),
      } as never,
    })
    await app.run()
    await app.stop()
    const logged = JSON.stringify(mocks.emitNervesEvent.mock.calls)
    expect(logged).not.toContain("908172635401234567")
    expect(logged).toContain("private owner [redacted]")
  })
  it("declines non-callback updates and callbacks when no approval transport exists", async () => {
    const f = defaultFixture()
    mocks.createTelegramApprovalRuntime.mockReturnValue(undefined)
    createTelegramSenseApp({
      agentName: "slugger", credentials, api: f.api, offsetStore: { load: () => 0, save: vi.fn() },
      runTurn: mocks.runSenseTurn,
    })
    await expect(f.getOnUpdate()({ update_id: 1 })).resolves.toBe(false)
    await expect(f.getOnUpdate()({ update_id: 2, callback_query: { id: "q", from: { id: 42 } } })).resolves.toBe(false)
  })

  it("validates proactive messages and forwards the exact caller signal", async () => {
    const f = defaultFixture()
    const app = createTelegramSenseApp({ agentName: "slugger", credentials })
    const controller = new AbortController()
    await app.sendProactive("  hello  ", controller.signal)
    expect(mocks.sendTelegramText).toHaveBeenCalledWith(f.api, "43", "hello", {
      signal: controller.signal,
      ...MARKDOWN_SEND,
    })
    await expect(app.sendProactive("   ")).rejects.toThrow("proactive message is missing")
  })

  it("records approval-runtime owner effects through the configured relationship session", async () => {
    defaultFixture()
    const app = createTelegramSenseApp({ ownerSession: butlerOwnerSession, agentName: "sanctuary", credentials, productContext: {} as never })
    const runtimeOptions = mocks.createTelegramApprovalRuntime.mock.calls.at(-1)?.[0] as { effects: { sendText(input: { idempotencyKey: string; chatId: string; text: string; authorClass: "control"; causalEventId?: string }): Promise<number[]> } }
    await expect(runtimeOptions.effects.sendText({ idempotencyKey: "approval:coverage", chatId: "43", text: "Approval text", authorClass: "control" })).resolves.toEqual([71])
    await expect(runtimeOptions.effects.sendText({ idempotencyKey: "approval:causal-coverage", chatId: "43", text: "Approval text", authorClass: "control", causalEventId: "missing-causal-event" })).resolves.toEqual([71])
    expect(fs.existsSync(path.join(isolatedRoot, "state", "telegram", "effects"))).toBe(true)
    await app.stop()
  })

  it("queues a Telegram await result when its direct request binding is unavailable", async () => {
    defaultFixture()
    createTelegramSenseApp({ agentName: "slugger", credentials })
    const fileAwait = awaitingToolDefinitions.find((definition) => definition.tool.function.name === "await_condition")!
    const resolveAwait = awaitingToolDefinitions.find((definition) => definition.tool.function.name === "resolve_await")!
    await fileAwait.handler({ name: "telegram_queue_fallback", condition: "ready", cadence: "5m", alert: "bluebubbles" }, {
      currentSession: { friendId: "ari", channel: "bluebubbles", key: "bluebubbles:missing-binding", sessionPath: "" },
    } as never)
    await resolveAwait.handler({ name: "telegram_queue_fallback", verdict: "yes", observation: "ready" }, undefined)
    expect(fs.readdirSync(path.join(isolatedRoot, "state", "pending", "self", "inner", "dialog"))).toHaveLength(1)
  })

  it("contains a primitive Telegram await authorization failure", async () => {
    const f = defaultFixture()
    const app = createTelegramSenseApp({ agentName: "slugger", credentials, authorizeEffect: vi.fn(async () => { throw "primitive authorization failure" }) })
    await expect(app.sendAwaitFollowUp({ friendId: "ari", channel: "telegram", key: "telegram:key", requestId: "request-1", content: "ready", intent: "generic_outreach" })).resolves.toEqual({ status: "blocked", detail: "primitive authorization failure" })
    await app.stop()
    expect(f.api.stop).toHaveBeenCalledOnce()
  })

  it("loads credentials, explains missing runtime config, and fails production start on an unbound bot identity", async () => {
    expect(loadTelegramSenseCredentials("slugger")).toEqual(credentials)
    mocks.readRuntimeCredentialConfig.mockReturnValueOnce({ ok: false, reason: "missing" })
    expect(() => loadTelegramSenseCredentials("slugger")).toThrow("actor: agent-runnable")
    defaultFixture()
    await expect(startTelegramSenseApp("slugger")).rejects.toThrow("canonical numeric bot id")
    expect(mocks.createTelegramBotApi).not.toHaveBeenCalled()
  })

  it.each(["runtime", "machine"])("refuses Sanctuary startup when the %s credential inventory is unavailable", async (owner) => {
    defaultFixture()
    mocks.readRuntimeCredentialConfig.mockReturnValue({ ok: owner !== "runtime", config: {} })
    mocks.readMachineRuntimeCredentialConfig.mockReturnValue({ ok: owner !== "machine", config: {} })
    await expect(startTelegramSenseApp("sanctuary")).rejects.toThrow("credential inventory is unavailable")
    expect(mocks.openSanctuaryResidentAuthority).not.toHaveBeenCalled()
    expect(mocks.createTelegramBotApi).not.toHaveBeenCalled()
  })

  it("keeps managed startup pending through delayed gateway pins instead of repeatedly exiting", async () => {
    vi.useFakeTimers()
    const f = defaultFixture()
    fs.copyFileSync("deploy/unraid/sanctuary.ouro/tool-profiles.json", path.join(isolatedRoot, "tool-profiles.json"))
    const now = new Date().toISOString()
    await new FileFriendStore(path.join(isolatedRoot, "friends")).put("ari", {
      id: "ari", name: "Ari", trustLevel: "family", admissionState: "active", initiativePolicy: "proactive", capabilityProfileId: "sanctuary-owner",
      externalIds: [{ provider: "telegram-user", externalId: "42", tenantId: "777", linkedAt: now }], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1,
    })
    mocks.readRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {} })
    mocks.readMachineRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {} })
    const gateway = { credentials: { botId: "777", authorizedUserId: "42", authorizedChatId: "42" }, authorityTransport: {
      api: f.api, settleTransport: vi.fn(), downloadFile: vi.fn(), metadataForUpdate: vi.fn(), admitChat: vi.fn(), revokeChat: vi.fn(),
    } }
    mocks.openSanctuaryResidentAuthority.mockImplementation(() => { throw Object.assign(new Error("pins not published"), { code: "ENOENT" }) })
    let finished = false
    const start = startTelegramSenseApp("sanctuary", true).finally(() => { finished = true })
    const observed = start.catch((error) => error)
    try {
      await vi.advanceTimersByTimeAsync(30_000)
      expect(finished).toBe(false)
      expect(mocks.createTelegramBotApi).not.toHaveBeenCalled()
      expect(mocks.openSanctuaryResidentAuthority.mock.calls.length).toBeGreaterThan(1)
      expect(mocks.emitNervesEvent.mock.calls.filter(([event]) => event.event === "senses.sanctuary_gateway_waiting")).toHaveLength(1)
      mocks.openSanctuaryResidentAuthority.mockReturnValue(gateway)
      await vi.advanceTimersByTimeAsync(1_000)
      const app = await observed
      expect(app).not.toBeInstanceOf(Error)
      // The production start asks the Butler's product for its house runtime and hands it to the app.
      expect(mocks.createSanctuaryToolContext).toHaveBeenCalledWith("sanctuary")
      expect(mocks.createTelegramApprovalRuntime.mock.calls.at(-1)?.[0]?.toolContext).toMatchObject({ sanctuary: true, agentRoot: "/bundles/sanctuary.ouro" })
      await (app as Awaited<ReturnType<typeof startTelegramSenseApp>>).run()
      // The gateway's verifier reaches the failsafe sweep, or a protective notice would never go out.
      expect(mocks.sweepTelegramSystemFailsafes).toHaveBeenCalledWith(expect.objectContaining({ verifyProtectiveState: expect.any(Function) }))
      await app.stop()
      expect(f.api.stop).toHaveBeenCalledOnce()
    } finally { vi.useRealTimers() }
  })

  it.each([Object.assign(new Error("unsafe pins"), { code: "EACCES" }), null])("never waits or falls back on unsafe gateway metadata (%s)", async (failure) => {
    defaultFixture()
    mocks.readRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {} })
    mocks.readMachineRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {} })
    mocks.openSanctuaryResidentAuthority.mockImplementation(() => { throw failure })
    await expect(startTelegramSenseApp("sanctuary", true)).rejects.toBe(failure)
    expect(mocks.createTelegramBotApi).not.toHaveBeenCalled()
  })
  it.each(["sanctuary", "butler", "slugger"])("closes only its owned gateway when %s composition fails", async (agentName) => {
    defaultFixture()
    const stop = vi.fn()
    mocks.readRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {
      telegramBotToken: "777:secret", telegramAuthorizedUserId: "42", telegramAuthorizedChatId: "43",
    } })
    mocks.readMachineRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {} })
    mocks.openSanctuaryResidentAuthority.mockReturnValue({
      credentials: { botId: "777", authorizedUserId: "42", authorizedChatId: "43" },
      authorityTransport: { api: { stop } },
    })
    await expect(startTelegramSenseApp(agentName)).rejects.toThrow("private user-bound chat")
    expect(stop).toHaveBeenCalledTimes(agentName === "slugger" ? 0 : 1)
  })

  it("runs one-shot production event and await adapters through a transient Telegram app", async () => {
    // Owner messages are held 23:00-08:00 Los Angeles time (proactive pacing); pin midday there so this test passes at any hour and on any machine.
    vi.stubEnv("TZ", "America/Los_Angeles")
    vi.useFakeTimers({ toFake: ["Date"], shouldAdvanceTime: true, now: new Date("2026-10-20T19:00:00.000Z") })
    const f = defaultFixture()
    f.api.request.mockResolvedValue({ message_id: 71 })
    mocks.readRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {
      telegramBotToken: "777:secret",
      telegramAuthorizedUserId: "42",
      telegramAuthorizedChatId: "42",
    } })
    fs.writeFileSync(path.join(isolatedRoot, "tool-profiles.json"), JSON.stringify({ version: 2, profiles: {
      "sanctuary-owner": { version: 1, contextScopes: ["household.private"], toolNames: [], effectScopes: ["telegram.owner_event", "telegram.proactive"] },
      "sanctuary-household": { version: 1, contextScopes: ["own_requests"], toolNames: [], effectScopes: ["telegram.request_return"] },
    } }))
    const friends = new FileFriendStore(path.join(isolatedRoot, "friends"))
    const now = new Date().toISOString()
    await friends.put("ari", { id: "ari", name: "Ari", trustLevel: "family", admissionState: "active", initiativePolicy: "proactive", capabilityProfileId: "sanctuary-owner",
      externalIds: [{ provider: "telegram-user", externalId: "42", tenantId: "777", linkedAt: now }], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1 })

    const gatewayApi = { request: vi.fn(), stop: vi.fn() }
    const authorityTransport = {
      api: gatewayApi, settleTransport: vi.fn(), downloadFile: vi.fn(), metadataForUpdate: vi.fn(),
      admitChat: vi.fn(), revokeChat: vi.fn(),
    }
    mocks.readRuntimeCredentialConfig.mockReturnValueOnce({ ok: true, config: { telegramAuthorizedUserId: "42", telegramAuthorizedChatId: "42" } })
    mocks.readMachineRuntimeCredentialConfig.mockReturnValue({ ok: true, config: {} })
    mocks.openSanctuaryResidentAuthority.mockReturnValue({
      credentials: { botId: "777", authorizedUserId: "42", authorizedChatId: "42" }, authorityTransport,
    })
    // The Butler names its owner route in agent.json; building the app reads it and sends nothing.
    mocks.loadAgentConfig.mockReturnValueOnce({ senses: { telegram: { enabled: true, ownerNoticesTo: { cardUrl: "http://127.0.0.1:9/.well-known/agent-card.json", did: "did:key:z6MkppLXDVabJRdmx5bFg1W8SKxMLwbccrxW8Y5PhYmKkGKt" } } } })
    const sanctuary = await startTelegramSenseApp("sanctuary")
    expect(mocks.openSanctuaryResidentAuthority).toHaveBeenCalledWith({ telegramAuthorizedUserId: "42", telegramAuthorizedChatId: "42" }, {})
    await sanctuary.stop()
    expect(gatewayApi.stop).toHaveBeenCalledOnce()

    await sendTelegramExternalEventDecision("slugger", { source: "health", eventId: "books", generation: 1, text: "Books recovered." })
    await expect(sendTelegramOwnerNotice("slugger", { noticeId: "delegated:t1", text: "Delegated command from you." })).resolves.toBe("sent")
    await sendTelegramDelegatedAuditNotice("slugger", { noticeId: "delegated:t2", text: "Another delegated command from you." })
    await expect(sendTelegramAwaitFollowUp("slugger", { friendId: "sibling", channel: "telegram", key: "telegram:777:888", content: "Ready", intent: "generic_outreach" })).resolves.toMatchObject({ status: "blocked" })

    expect(mocks.sendTelegramText).toHaveBeenCalledWith(f.api, "42", "Books recovered.", {
      ...MARKDOWN_SEND,
    })
    expect(mocks.sendTelegramText).toHaveBeenCalledWith(f.api, "42", "Delegated command from you.", {
      ...MARKDOWN_SEND,
    })
    expect(mocks.sendTelegramText).toHaveBeenCalledWith(f.api, "42", "Another delegated command from you.", {
      ...MARKDOWN_SEND,
    })
    expect(f.api.stop).toHaveBeenCalledTimes(4)
  })
})
