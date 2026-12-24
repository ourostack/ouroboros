import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { afterEach, describe, expect, it, vi } from "vitest"

vi.mock("fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("fs")>()
  return { ...actual, readFileSync: vi.fn(actual.readFileSync) }
})

import { bindPrivilegedFailsafeArtifact, ExternalEventScanCache, readExternalEventRecord, type ExternalEventRecord } from "../../heart/external-events/router"
import {
  FileTelegramEffectJournal,
  createTelegramAuthorizedEffectExecutor,
  isSystemFailsafeNotice,
  reconcileTelegramSystemFailsafe,
  recordTelegramEffectsInSession,
  sweepTelegramSystemFailsafes,
} from "../../senses/telegram-effect-adapter"
import { loadProduct } from "../../heart/product/active"
import { SAMPLE_PRODUCT_PATH, sampleProduct, useSampleProduct } from "../test-helpers/sample-product"

const FAILSAFE_NOTICE = sampleProduct.eventSources!["house-watch"]!.privileged![0]!.failsafeNotice!
const roots: string[] = []
const target = { kind: "approved_relationship" as const, friendId: "ari", sessionKey: "telegram:ari" }
const authorization = { allowed: true as const, receiptId: "owner-proactive-v1", expiresAt: "2099-01-01T00:00:00.000Z", transport: { chatId: "42" } }

function root(name: string): string {
  const value = fs.mkdtempSync(path.join(os.tmpdir(), `${name}-`))
  roots.push(value)
  return value
}

function record(overrides: Partial<ExternalEventRecord> = {}): ExternalEventRecord {
  const eventRoot = root("failsafe-event")
  const recordPath = path.join(eventRoot, overrides.agent ?? "caretaker", "house-watch", "spend-guard.json")
  fs.mkdirSync(path.dirname(recordPath), { recursive: true })
  const value = {
    schemaVersion: 2 as const,
    agent: "caretaker",
    source: "house-watch",
    eventType: "watch.protective_action",
    eventId: "spend-guard",
    summary: "Downloads were paused by the spend guard.",
    evidence: ["protective action receipt: downloads:pause:2026-08-29"],
    payloadPath: null,
    priority: "critical",
    receivedAt: "2026-08-29T19:55:00.000Z",
    recordPath,
    duplicateCount: 0,
    updatedAt: "2026-08-29T19:56:00.000Z",
    version: 1,
    observationRevision: "a".repeat(64),
    observationDigest: "b".repeat(64),
    transition: "opened" as const,
    executionState: "retry_wait" as const,
    generation: 1,
    attemptCount: 1,
    claimOwner: null,
    claimExpiresAt: null,
    nextAttemptAt: "2026-08-29T19:56:01.000Z",
    lastError: "model provider unavailable",
    disposition: null,
    pendingObservation: null,
    dispatchEnabled: true,
    shouldWake: false,
    privilegedIngressNonce: "c".repeat(64),
    privilegedProtectiveAction: {
      action: "downloads.pause" as const,
      actionReceipt: "downloads:pause:2026-08-29",
      transitionId: "spend-pause:2026-08-29",
      critical: true,
      createdAt: "2026-08-29T19:55:00.000Z",
      expiresAt: "2026-08-29T20:10:00.000Z",
      verification: { verified: true, digest: "d".repeat(64), observedAt: "2026-08-29T19:55:01.000Z" },
    },
    ...overrides,
  }
  fs.writeFileSync(recordPath, `${JSON.stringify(value, null, 2)}\n`, { mode: 0o600 })
  return value
}

afterEach(() => {
  vi.restoreAllMocks()
  for (const value of roots.splice(0)) fs.rmSync(value, { recursive: true, force: true })
})

describe("Telegram system failsafe", () => {
  useSampleProduct()

  it("sends only the words the product declared for the action its host took", async () => {
    const execute = vi.fn()
    const base = { now: () => "2026-08-29T19:58:01.000Z", target, verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "downloads:paused" })), execute, recordArtifact: vi.fn(), bindArtifact: vi.fn() }
    const other = record({ privilegedProtectiveAction: { ...record().privilegedProtectiveAction!, action: "downloads.resume" } })
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: other })).resolves.toEqual({ sent: false, reason: "policy_blocked" })
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: record({ eventType: "watch.observation" }) })).resolves.toEqual({ sent: false, reason: "noncritical" })
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: { ...record(), source: "house-health" } })).resolves.toEqual({ sent: false, reason: "noncritical" })
    expect(isSystemFailsafeNotice(FAILSAFE_NOTICE)).toBe(true)
    expect(isSystemFailsafeNotice(`${FAILSAFE_NOTICE} `)).toBe(false)

    const kind = { eventType: "watch.protective_action", action: "downloads.pause" }
    const load = (kinds: object[]) => loadProduct(SAMPLE_PRODUCT_PATH, () => ({ product: { seamVersion: 1, id: "sample", agents: ["caretaker"], eventSources: { "house-watch": { ready: async () => {}, privileged: kinds } } } }))
    load([{ ...kind, protective: true }])
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: record() })).resolves.toEqual({ sent: false, reason: "policy_blocked" })
    // Words declared for something the host only saw are not a notice of an action it took.
    load([{ ...kind, protective: false, failsafeNotice: "seen" }])
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: record() })).resolves.toEqual({ sent: false, reason: "noncritical" })
    expect(isSystemFailsafeNotice("seen")).toBe(false)
    loadProduct(undefined)
    expect(isSystemFailsafeNotice(FAILSAFE_NOTICE)).toBe(false)
    expect(execute).not.toHaveBeenCalled()
  })

  it("sends one fixed typed artifact after the bounded outage window and binds verification to the canonical event and owner session", async () => {
    const initial = record()
    const store = new FileTelegramEffectJournal(root("failsafe-journal"))
    const request = vi.fn(async () => ({ message_id: 77 }))
    const execute = createTelegramAuthorizedEffectExecutor({ store, api: { request }, authorize: () => authorization })
    const sessionPath = path.join(root("failsafe-session"), "session.json")

    const result = await reconcileTelegramSystemFailsafe({
      record: initial,
      now: () => "2026-08-29T19:58:01.000Z",
      target,
      verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "downloads-read:queue-paused:sha256:verified" })),
      execute,
      recordArtifact: async (artifact) => { await recordTelegramEffectsInSession({ store, sessionPath, artifacts: [artifact] }) },
      bindArtifact: bindPrivilegedFailsafeArtifact,
    })

    expect(result).toMatchObject({ sent: true, artifactId: expect.stringMatching(/^[a-f0-9]{64}$/u) })
    expect(request).toHaveBeenCalledTimes(1)
    expect(request).toHaveBeenCalledWith("sendMessage", expect.objectContaining({ text: FAILSAFE_NOTICE }), undefined)
    const artifact = store.read(result.artifactId!)
    expect(artifact).toMatchObject({ authorClass: "system_failsafe", effect: { kind: "text", text: FAILSAFE_NOTICE } })
    const persisted = readExternalEventRecord(initial.recordPath)
    expect(persisted.privilegedFailsafe).toMatchObject({ artifactId: artifact.id, verificationRef: "downloads-read:queue-paused:sha256:verified" })
    const session = JSON.parse(fs.readFileSync(sessionPath, "utf8")) as { events: Array<{ role: string; name: string; content: string; relations: { references: string[] } }> }
    expect(session.events).toEqual([expect.objectContaining({ role: "system", name: "telegram-system-failsafe", content: expect.stringContaining(FAILSAFE_NOTICE) })])
  })

  it("denies noncritical, model-healthy, policy-blocked, unverified, unsupported-action, and pre-window states without preparing an effect", async () => {
    const execute = vi.fn()
    const base = { now: () => "2026-08-29T19:58:01.000Z", target, execute, recordArtifact: vi.fn(), bindArtifact: vi.fn() }
    const cases = [
      record({ privilegedProtectiveAction: { ...record().privilegedProtectiveAction!, critical: false } }),
      record({ executionState: "handled", lastError: null }),
      record({ dispatchEnabled: false }),
      record({ privilegedProtectiveAction: { ...record().privilegedProtectiveAction!, action: "unsupported.action" as never } }),
      record({ privilegedProtectiveAction: { ...record().privilegedProtectiveAction!, verification: { verified: false, digest: "e".repeat(64), observedAt: "2026-08-29T19:55:01.000Z" } } }),
    ]
    for (const candidate of cases) {
      await expect(reconcileTelegramSystemFailsafe({ ...base, record: candidate, verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "verified" })) })).resolves.toMatchObject({ sent: false })
    }
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: record(), now: () => "2026-08-29T19:57:59.999Z", verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "verified" })) })).resolves.toMatchObject({ sent: false, reason: "unavailability_window" })
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: record({ privilegedProtectiveAction: { ...record().privilegedProtectiveAction!, expiresAt: "2026-08-29T19:58:00.000Z" } }), verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "verified" })) })).resolves.toMatchObject({ sent: false, reason: "expired" })
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: record(), verifyProtectiveState: vi.fn(async () => ({ verified: false, reference: "downloads-read:not-paused" })) })).resolves.toMatchObject({ sent: false, reason: "unverified" })
    await expect(reconcileTelegramSystemFailsafe({ ...base, record: record(), verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "" })) })).resolves.toMatchObject({ sent: false, reason: "unverified" })
    expect(execute).not.toHaveBeenCalled()
  })

  it("recovers a crash after Telegram acceptance without sending twice and remains once-only after event binding", async () => {
    const initial = record()
    const storeRoot = root("failsafe-crash-journal")
    const store = new FileTelegramEffectJournal(storeRoot)
    const request = vi.fn(async () => ({ message_id: 88 }))
    const execute = createTelegramAuthorizedEffectExecutor({ store, api: { request }, authorize: () => authorization })
    const sessionPath = path.join(root("failsafe-crash-session"), "session.json")
    const common = {
      now: () => "2026-08-29T19:58:01.000Z",
      target,
      verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "downloads-read:queue-paused:sha256:crash" })),
      execute,
      bindArtifact: bindPrivilegedFailsafeArtifact,
    }

    await expect(reconcileTelegramSystemFailsafe({ ...common, record: initial, recordArtifact: async () => { throw new Error("crash before continuity") } })).rejects.toThrow("crash before continuity")
    expect(request).toHaveBeenCalledTimes(1)
    const recovered = await reconcileTelegramSystemFailsafe({ ...common, record: readExternalEventRecord(initial.recordPath), recordArtifact: async (artifact) => { await recordTelegramEffectsInSession({ store, sessionPath, artifacts: [artifact] }) } })
    expect(recovered.sent).toBe(true)
    expect(request).toHaveBeenCalledTimes(1)
    await expect(reconcileTelegramSystemFailsafe({ ...common, record: readExternalEventRecord(initial.recordPath), recordArtifact: vi.fn() })).resolves.toMatchObject({ sent: false, reason: "already_recorded" })
    expect(request).toHaveBeenCalledTimes(1)
  })

  it("an idle sweep with a shared scan cache re-reads no unchanged or corrupt record and still acts on a changed one", async () => {
    const ineligible = record({ executionState: "handled", lastError: null })
    const eventRoot = path.dirname(path.dirname(path.dirname(ineligible.recordPath)))
    const corruptPath = path.join(path.dirname(ineligible.recordPath), "corrupt.json")
    fs.writeFileSync(corruptPath, "{not json")
    const scanCache = new ExternalEventScanCache()
    const store = new FileTelegramEffectJournal(root("failsafe-idle-journal"))
    const request = vi.fn(async () => ({ message_id: 77 }))
    const execute = createTelegramAuthorizedEffectExecutor({ store, api: { request }, authorize: () => authorization })
    const common = { eventRoot, target, verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "downloads-read:queue-paused:sha256:idle" })), execute, recordArtifact: vi.fn(async () => undefined), scanCache, now: () => "2026-08-29T19:58:01.000Z" }
    const readsOf = (file: string): number => vi.mocked(fs.readFileSync).mock.calls.filter(([p]) => String(p) === file).length

    await expect(sweepTelegramSystemFailsafes(common)).resolves.toEqual({ inspected: 1, sent: 0 })
    vi.mocked(fs.readFileSync).mockClear()
    for (let tick = 0; tick < 5; tick += 1) await expect(sweepTelegramSystemFailsafes(common)).resolves.toEqual({ inspected: 1, sent: 0 })
    expect(readsOf(ineligible.recordPath)).toBe(0)
    expect(readsOf(corruptPath)).toBe(0)

    const changed = { ...JSON.parse(fs.readFileSync(ineligible.recordPath, "utf8")), executionState: "retry_wait", lastError: "boom" }
    fs.writeFileSync(ineligible.recordPath, JSON.stringify(changed))
    vi.mocked(fs.readFileSync).mockClear()
    await expect(sweepTelegramSystemFailsafes(common)).resolves.toEqual({ inspected: 1, sent: 1 })
    expect(request).toHaveBeenCalledTimes(1)
  })

  it("sends once across ticks with a shared cache and re-reads the record after the receipt is bound", async () => {
    const eligible = record()
    const eventRoot = path.dirname(path.dirname(path.dirname(eligible.recordPath)))
    const store = new FileTelegramEffectJournal(root("failsafe-once-journal"))
    const request = vi.fn(async () => ({ message_id: 55 }))
    const execute = vi.fn(createTelegramAuthorizedEffectExecutor({ store, api: { request }, authorize: () => authorization }))
    const common = { eventRoot, target, verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "downloads-read:queue-paused:sha256:once" })), execute, recordArtifact: vi.fn(async () => undefined), scanCache: new ExternalEventScanCache(), now: () => "2026-08-29T19:58:01.000Z" }

    vi.mocked(fs.readFileSync).mockClear()
    await expect(sweepTelegramSystemFailsafes(common)).resolves.toEqual({ inspected: 1, sent: 1 })
    expect(execute).toHaveBeenCalledTimes(1)
    vi.mocked(fs.readFileSync).mockClear()
    await expect(sweepTelegramSystemFailsafes(common)).resolves.toEqual({ inspected: 0, sent: 0 })
    expect(execute).toHaveBeenCalledTimes(1)
    expect(request).toHaveBeenCalledTimes(1)
    expect(vi.mocked(fs.readFileSync).mock.calls.filter(([p]) => String(p) === eligible.recordPath).length).toBeGreaterThanOrEqual(1)
    expect(readExternalEventRecord(eligible.recordPath).privilegedFailsafe).toBeTruthy()
  })

  it("does not let receipted records starve newer ones past the 32-record cap", async () => {
    const first = record()
    const eventRoot = path.dirname(path.dirname(path.dirname(first.recordPath)))
    const dir = path.dirname(first.recordPath)
    const base = JSON.parse(fs.readFileSync(first.recordPath, "utf8"))
    for (let i = 0; i < 32; i += 1) {
      const id = `a-done-${String(i).padStart(2, "0")}`
      const p = path.join(dir, `${id}.json`)
      fs.writeFileSync(p, JSON.stringify({ ...base, eventId: id, recordPath: p, privilegedFailsafe: { artifactId: "e".repeat(64), verificationRef: "v", recordedAt: "2026-08-29T19:58:00.000Z" } }))
    }
    const secondPath = path.join(dir, "z-second.json")
    fs.writeFileSync(secondPath, JSON.stringify({ ...base, eventId: "z-second", recordPath: secondPath }))
    const execute = vi.fn(async () => { throw new Error("not reached") })
    const result = await sweepTelegramSystemFailsafes({ eventRoot, target, verifyProtectiveState: vi.fn(async () => ({ verified: false, reference: "" })), execute: execute as never, recordArtifact: vi.fn(), now: () => "2026-08-29T19:58:01.000Z" })
    expect(result).toEqual({ inspected: 2, sent: 0 })
  })

  it("acts on the product agent's events under either of its names, and on no other agent's", async () => {
    const store = new FileTelegramEffectJournal(root("failsafe-names-journal"))
    const execute = createTelegramAuthorizedEffectExecutor({ store, api: { request: vi.fn(async () => ({ message_id: 101 })) }, authorize: () => authorization })
    const common = {
      target, now: () => "2026-08-29T19:58:01.000Z", execute, recordArtifact: vi.fn(async () => undefined),
      verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "downloads-read:queue-paused:sha256:names" })),
    }
    const renamed = record({ agent: "old-caretaker" })
    await expect(sweepTelegramSystemFailsafes({ ...common, eventRoot: path.dirname(path.dirname(path.dirname(renamed.recordPath))) })).resolves.toEqual({ inspected: 1, sent: 1 })
    const other = record({ agent: "slugger" })
    await expect(sweepTelegramSystemFailsafes({ ...common, eventRoot: path.dirname(path.dirname(path.dirname(other.recordPath))) })).resolves.toEqual({ inspected: 0, sent: 0 })
    await expect(reconcileTelegramSystemFailsafe({ ...common, record: other, bindArtifact: vi.fn() })).resolves.toMatchObject({ sent: false, reason: "noncritical" })
  })

  it("sweeps eligible persisted events with and without an injected clock", async () => {
    const eligible = record()
    const eventRoot = path.dirname(path.dirname(path.dirname(eligible.recordPath)))
    const store = new FileTelegramEffectJournal(root("failsafe-sweep-journal"))
    const execute = createTelegramAuthorizedEffectExecutor({ store, api: { request: vi.fn(async () => ({ message_id: 99 })) }, authorize: () => authorization })
    const common = {
      eventRoot,
      target,
      verifyProtectiveState: vi.fn(async () => ({ verified: true, reference: "downloads-read:queue-paused:sha256:sweep" })),
      execute,
      recordArtifact: vi.fn(async () => undefined),
    }

    await expect(sweepTelegramSystemFailsafes({ ...common, now: () => "2026-08-29T19:58:01.000Z" })).resolves.toEqual({ inspected: 1, sent: 1 })

    const ineligible = record({ executionState: "handled", lastError: null })
    const ineligibleRoot = path.dirname(path.dirname(path.dirname(ineligible.recordPath)))
    await expect(sweepTelegramSystemFailsafes({ ...common, eventRoot: ineligibleRoot })).resolves.toEqual({ inspected: 1, sent: 0 })
  })
})
