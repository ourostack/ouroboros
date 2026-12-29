import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { describe, expect, it, vi } from "vitest"
import {
  cacheProviderCredentialRecords,
  createProviderCredentialRecord,
  resetProviderCredentialCache,
} from "../../../heart/provider-credentials"
import { buildHabitPrivateWakeCommand } from "../../../heart/daemon/habit-private-wake"

const privateRuntimeModulePath = "../../../heart/private-runtime"

type PrivateRuntimeModule = Record<string, any>

async function loadPrivateRuntime(): Promise<PrivateRuntimeModule> {
  return import(privateRuntimeModulePath)
}

function tempLedgerPath(): string {
  return path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-private-runtime-")), "decisions.jsonl")
}

function tempBundlesRoot(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), "ouro-private-runtime-bundles-"))
}

function writeAgentBundle(
  bundlesRoot: string,
  agent = "slugger",
  overrides: Record<string, unknown> = {},
): void {
  const agentRoot = path.join(bundlesRoot, `${agent}.ouro`)
  fs.mkdirSync(agentRoot, { recursive: true })
  fs.writeFileSync(path.join(agentRoot, "agent.json"), `${JSON.stringify({
    version: 2,
    enabled: true,
    humanFacing: { provider: "minimax", model: "MiniMax-M2.5" },
    agentFacing: { provider: "openai-codex", model: "gpt-5.5" },
    senses: {},
    ...overrides,
  }, null, 2)}\n`, "utf-8")
}

function readLedger(pathname: string): Array<Record<string, unknown>> {
  if (!fs.existsSync(pathname)) return []
  return fs.readFileSync(pathname, "utf-8")
    .trim()
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line) as Record<string, unknown>)
}

function cacheTestProviderCredentials(agent = "slugger"): { minimaxRevision: string; openaiRevision: string } {
  resetProviderCredentialCache()
  const minimax = createProviderCredentialRecord({
    provider: "minimax",
    credentials: { apiKey: "minimax-test-key" },
    config: {},
    provenance: { source: "manual" },
    now: new Date("2026-07-03T19:59:00.000Z"),
  })
  const openaiCodex = createProviderCredentialRecord({
    provider: "openai-codex",
    credentials: { oauthAccessToken: "codex-token", refreshToken: "codex-refresh", expiresAt: 4102444800000 },
    config: {},
    provenance: { source: "manual" },
    now: new Date("2026-07-03T19:58:00.000Z"),
  })
  cacheProviderCredentialRecords(agent, [minimax, openaiCodex], new Date("2026-07-03T20:00:00.000Z"))
  return {
    minimaxRevision: minimax.revision,
    openaiRevision: openaiCodex.revision,
  }
}

function privateTurnRequest(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    agent: "slugger",
    origin: "habit.poke",
    reason: "manual habit poke",
    providerLane: "inner",
    triggerSource: "manual",
    idempotencyKey: "habit:slugger:heartbeat:manual:2026-07-03T20:00:00.000Z",
    budgetClass: "interactive",
    originRefs: [
      { kind: "habit", id: "heartbeat" },
      { kind: "session", id: "sess_123" },
    ],
    turn: {
      kind: "habit",
      prompt: "Run the heartbeat habit.",
    },
    ...overrides,
  }
}

function policyDeps(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ledgerPath: tempLedgerPath(),
    now: () => "2026-07-03T20:00:00.000Z",
    resolveProviderLane: vi.fn(async () => ({
      lane: "inner",
      provider: "openai-codex",
      model: "gpt-5.5",
      source: "agent.json",
      credentialRevision: "cred_openai_codex",
    })),
    readProviderCredentialPool: vi.fn(),
    pingProvider: vi.fn(),
    emitNervesEvent: vi.fn(),
    ...overrides,
  }
}

describe("private-runtime public API", () => {
  it("exports the policy, ledger, fingerprint, and reader entrypoints", async () => {
    const privateRuntime = await loadPrivateRuntime()

    expect(privateRuntime.createPrivateTurnRequestFingerprint).toEqual(expect.any(Function))
    expect(privateRuntime.createPrivateTurnIdempotencyKey).toEqual(expect.any(Function))
    expect(privateRuntime.requestPrivateTurnDecision).toEqual(expect.any(Function))
    expect(privateRuntime.recordPrivateTurnDecision).toEqual(expect.any(Function))
    expect(privateRuntime.readPrivateTurnLedger).toEqual(expect.any(Function))
  })
})

describe("private-runtime request identity", () => {
  it("creates a canonical fingerprint from the spend-relevant request fields", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const request = privateTurnRequest({
      originRefs: [
        { id: "sess_123", kind: "session" },
        { id: "heartbeat", kind: "habit" },
      ],
    })
    const sameRequestDifferentKeyOrder = privateTurnRequest({
      originRefs: [
        { kind: "habit", id: "heartbeat" },
        { kind: "session", id: "sess_123" },
      ],
    })

    const fingerprint = privateRuntime.createPrivateTurnRequestFingerprint(request)

    expect(fingerprint).toMatch(/^ptr_[0-9a-f]{64}$/)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(sameRequestDifferentKeyOrder)).toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ agent: "ouroboros" }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ origin: "await.expiry" }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ reason: "overdue habit catch-up" }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ providerLane: "outward" }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ triggerSource: "scheduled" }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ idempotencyKey: "habit:slugger:other" }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ budgetClass: "background" }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ originRefs: [{ kind: "habit", id: "other" }] }))).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest({ idempotencyKey: undefined }))).toMatch(/^ptr_[0-9a-f]{64}$/)
  })

  it("binds resolved provider metadata into executable request fingerprints", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const request = privateTurnRequest()
    const openaiLane = {
      lane: "inner",
      provider: "openai-codex",
      model: "gpt-5.5",
      source: "agent.json",
      credentialRevision: "cred-openai",
    }
    const minimaxLane = {
      lane: "inner",
      provider: "minimax",
      model: "MiniMax-M2.5",
      source: "agent.json",
      credentialRevision: "cred-minimax",
    }

    const fingerprint = privateRuntime.createPrivateTurnRequestFingerprint(request, openaiLane)

    expect(fingerprint).toMatch(/^ptr_[0-9a-f]{64}$/)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest(), openaiLane)).toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(request, minimaxLane)).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(request, { ...openaiLane, model: "gpt-5.4" })).not.toBe(fingerprint)
    expect(privateRuntime.createPrivateTurnRequestFingerprint(request, { ...openaiLane, credentialRevision: "cred-openai-2" })).not.toBe(fingerprint)
  })

  it("derives a stable idempotency key when one is not supplied", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const { idempotencyKey: _omitted, ...request } = privateTurnRequest()

    const key = privateRuntime.createPrivateTurnIdempotencyKey(request)

    expect(key).toMatch(/^ptk_[0-9a-f]{64}$/)
    expect(privateRuntime.createPrivateTurnIdempotencyKey({ ...request })).toBe(key)
    expect(privateRuntime.createPrivateTurnIdempotencyKey({ ...request, origin: "await.expiry" })).not.toBe(key)
  })
})

describe("private-runtime policy and ledger", () => {
  it("denies by default, records the decision, and never reads credentials or pings providers", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)

    expect(decision).toMatchObject({
      agent: "slugger",
      result: "deny",
      providerLane: {
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        source: "agent.json",
      },
    })
    expect(decision.requestFingerprint).toBe(privateRuntime.createPrivateTurnRequestFingerprint(privateTurnRequest(), {
      lane: "inner",
      provider: "openai-codex",
      model: "gpt-5.5",
      source: "agent.json",
      credentialRevision: "cred_openai_codex",
    }))
    expect(deps.resolveProviderLane).toHaveBeenCalledWith("slugger", "inner")
    expect(deps.readProviderCredentialPool).not.toHaveBeenCalled()
    expect(deps.pingProvider).not.toHaveBeenCalled()
    expect(readLedger(deps.ledgerPath as string)).toHaveLength(1)
  })

  it("allows verified daemon external events with the default policy", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "external event app-store-connect/feedback.created",
      triggerSource: "external-event",
      idempotencyKey: "external-event:slugger:app-store-connect:feedback-1",
      originRefs: [
        { kind: "external-event", id: "feedback-1", source: "app-store-connect", eventType: "feedback.created" },
        { kind: "queue-receipt", id: "msg-1" },
        { kind: "daemon-command", id: "external.event.submit" },
      ],
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "allow",
      executable: true,
      reason: "verified daemon external event",
      idempotencyKey: "external-event:slugger:app-store-connect:feedback-1",
    })
    expect(readLedger(deps.ledgerPath as string)).toHaveLength(1)
  })

  it("allows verified operator CLI messages with the default policy", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "operator CLI message",
      triggerSource: "operator-cli",
      idempotencyKey: "cli:message:slugger:msg-1",
      originRefs: [
        { kind: "cli-command", id: "ouro msg" },
        { kind: "daemon-receipt", id: "msg-1" },
      ],
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "allow",
      executable: true,
      reason: "verified operator CLI message",
      idempotencyKey: "cli:message:slugger:msg-1",
    })
    expect(readLedger(deps.ledgerPath as string)).toHaveLength(1)
  })

  it("allows a Shepherd escalation wake with the default policy, and only with its return id and sense refs", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()
    const request = (originRefs: Array<{ kind: string; id: string }>, key: string) => privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "Shepherd return",
      triggerSource: "shepherd",
      idempotencyKey: key,
      originRefs,
    })

    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "shepherd-return", id: "req-1" }, { kind: "sense", id: "shepherd" }], "shepherd:slugger:req-1"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "allow", executable: true, reason: "Shepherd escalation" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "shepherd-return", id: "req-2" }], "shepherd:slugger:req-2"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "shepherd-return", id: " " }, { kind: "sense", id: "shepherd" }], "shepherd:slugger:blank"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
  })

  it("denies an updater wake without its wait and command references", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = { ...policyDeps(), evaluatePolicy: undefined }
    const command = { kind: "cli-command", id: "ouro self-update" }
    const wait = { kind: "update-wait", id: "2026-12-24T00:00:00.000Z" }
    for (const input of [
      { origin: "daemon.private.wake", originRefs: [command] },
      { origin: "daemon.private.wake", originRefs: [wait] },
      { origin: "daemon.private.wake", originRefs: [command, { ...wait, id: " " }] },
      { origin: "habit.poke", originRefs: [command, wait] },
    ]) {
      const request = privateTurnRequest({ ...input, triggerSource: "self-update" })
      await expect(privateRuntime.requestPrivateTurnDecision(request, deps)).resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
    }
  })

  it("allows a health notice's wake only with the note and the health monitor's reference (#4336)", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = { ...policyDeps(), evaluatePolicy: undefined }
    const note = { kind: "health-notice", id: "1-abc.json" }
    const monitor = { kind: "daemon-entry", id: "health-monitor" }
    const decide = (origin: string, originRefs: Array<{ kind: string; id: string }>) =>
      privateRuntime.requestPrivateTurnDecision(privateTurnRequest({ origin, originRefs, triggerSource: "daemon-health" }), deps)
    for (const [origin, refs] of [
      ["daemon.private.wake", [note]],
      ["daemon.private.wake", [monitor]],
      ["daemon.private.wake", [{ ...note, id: " " }, monitor]],
      ["habit.poke", [note, monitor]],
    ] as const) await expect(decide(origin, [...refs])).resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
    await expect(decide("daemon.private.wake", [note, monitor])).resolves.toMatchObject({ result: "allow", executable: true, reason: "a daemon health result needs attention" })
  })

  it("allows a filed letter's wake only with the letter and the daemon's filing refs (2026-11-26)", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()
    const { letterFiledWake } = await import("../../../heart/letters/filed-note")
    const wake = letterFiledWake("slugger", { id: "ltr_A1", code: "L7" } as never)
    const request = (originRefs: Array<{ kind: string; id: string }>, key: string) => privateTurnRequest({
      origin: "daemon.private.wake",
      reason: wake.reason,
      triggerSource: wake.triggerSource,
      idempotencyKey: key,
      originRefs,
    })

    await expect(privateRuntime.requestPrivateTurnDecision(request(wake.originRefs, wake.idempotencyKey), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "allow", executable: true, reason: "a letter was filed for the agent's person" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "letter", id: "ltr_A2" }], "letter-filed:slugger:ltr_A2"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "letter", id: " " }, { kind: "daemon-command", id: "letters.file" }], "letter-filed:slugger:blank"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
  })

  it("allows an answered letter's wake only with the letter and the daemon's answer refs (2026-11-26)", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()
    const { letterAnsweredWake } = await import("../../../heart/letters/answered-note")
    const wake = letterAnsweredWake("slugger", { id: "ltr_A1", code: "L7" } as never)
    const request = (originRefs: Array<{ kind: string; id: string }>, key: string) => privateTurnRequest({ origin: "daemon.private.wake", reason: wake.reason, triggerSource: wake.triggerSource, idempotencyKey: key, originRefs })
    await expect(privateRuntime.requestPrivateTurnDecision(request(wake.originRefs, wake.idempotencyKey), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "allow", executable: true, reason: "the agent's person answered a letter" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "letter", id: "ltr_A2" }, { kind: "daemon-command", id: "letters.file" }], "letter-answered:slugger:ltr_A2"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
  })

  it("allows an expired letter's wake only with the letter and the expiry scheduler's refs (2026-11-26)", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()
    const { letterExpiredWake } = await import("../../../heart/letters/expired-note")
    const wake = letterExpiredWake("slugger", { id: "ltr_A1", code: "L7" } as never)
    const request = (originRefs: Array<{ kind: string; id: string }>, key: string) => privateTurnRequest({ origin: "daemon.private.wake", reason: wake.reason, triggerSource: wake.triggerSource, idempotencyKey: key, originRefs })
    await expect(privateRuntime.requestPrivateTurnDecision(request(wake.originRefs, wake.idempotencyKey), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "allow", executable: true, reason: "a letter expired with no answer" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "letter", id: "ltr_A2" }], "letter-expired:slugger:ltr_A2"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "scheduler", id: "letters-expiry" }], "letter-expired:slugger:ltr_A3"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
  })

  it("allows a Copilot app session reply wake only with its reply id and sense refs", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()
    const request = (originRefs: Array<{ kind: string; id: string }>, key: string) => privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "Copilot app session reply",
      triggerSource: "app-sessions",
      idempotencyKey: key,
      originRefs,
    })

    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "app-session-reply", id: "s1:10" }, { kind: "sense", id: "app-sessions" }], "app-sessions:slugger:1"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "allow", executable: true, reason: "Copilot app session reply" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "app-session-reply", id: "s1:20" }], "app-sessions:slugger:2"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "sense", id: "app-sessions" }], "app-sessions:slugger:3"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
  })

  it("allows a waiting message's next try only as a named retry", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = { ...policyDeps(), evaluatePolicy: undefined }
    const request = (originRefs: Array<{ kind: string; id: string }>, key: string) => privateTurnRequest({
      origin: "daemon.private.wake", reason: "a message is waiting", triggerSource: "message-retry", idempotencyKey: key, originRefs,
    })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "message-retry", id: "one" }], "message-retry:slugger:1"), deps))
      .resolves.toMatchObject({ result: "allow", executable: true })
    await expect(privateRuntime.requestPrivateTurnDecision(request([], "message-retry:slugger:2"), deps))
      .resolves.toMatchObject({ result: "deny" })
  })

  it("allows a delegated-work wake only with the work's id and status refs", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()
    const request = (originRefs: Array<{ kind: string; id: string }>, key: string) => privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "coding session coding-001 finished",
      triggerSource: "delegated-work",
      idempotencyKey: key,
      originRefs,
    })

    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "delegated-work", id: "coding-001" }, { kind: "delegated-work-status", id: "completed" }], "delegated-work:1"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "allow", executable: true, reason: "delegated work changed state" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "delegated-work", id: "coding-001" }], "delegated-work:2"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
    await expect(privateRuntime.requestPrivateTurnDecision(request([{ kind: "delegated-work-status", id: "completed" }], "delegated-work:3"), { ...deps, evaluatePolicy: undefined }))
      .resolves.toMatchObject({ result: "deny", deniedReason: "default policy deny" })
  })

  it("keeps spoofed operator CLI private wakes denied by default", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "operator CLI message without daemon receipt",
      triggerSource: "operator-cli",
      idempotencyKey: "cli:message:slugger:spoofed",
      originRefs: [
        { kind: "cli-command", id: "ouro msg" },
      ],
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "default policy deny",
    })
  })

  it.each([
    ["await-poke", [{ kind: "await", id: "hey_export" }, { kind: "daemon-command", id: "await.poke" }]],
    ["await-scheduler", [{ kind: "await", id: "hey_export" }, { kind: "scheduler", id: "await-scheduler" }]],
    ["await-expiry", [{ kind: "await", id: "hey_export" }, { kind: "await-alert", id: "expired" }]],
  ])("allows verified %s private wakes with the default policy", async (triggerSource, originRefs) => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: `${triggerSource} for hey_export`,
      triggerSource,
      idempotencyKey: `await:slugger:hey_export:${triggerSource}:2026-07-03T20:00:00.000Z`,
      originRefs,
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "allow",
      executable: true,
      reason: "verified daemon await check",
      triggerSource,
    })
  })

  const habitRefs = (trigger: string, source: { kind: string; id: string }, extra: Array<{ kind: string; id: string }> = []) => [
    { kind: "habit", id: "heartbeat" },
    { kind: "habit-trigger", id: trigger },
    { kind: "habit-occurrence", id: "2026-11-10T04:00:00.000Z" },
    source,
    ...extra,
  ]

  it.each([
    ["habit-cron", habitRefs("cron", { kind: "daemon-entry", id: "habit-scheduler" })],
    ["habit-overdue", habitRefs("overdue", { kind: "daemon-entry", id: "habit-scheduler" })],
    ["habit-manual", habitRefs("manual", { kind: "daemon-command", id: "habit.poke" })],
    ["habit-poke", habitRefs("poke", { kind: "daemon-command", id: "habit.probe" }, [{ kind: "capability", id: "no-send" }])],
  ])("allows verified %s private wakes with the default policy", async (triggerSource, originRefs) => {
    const privateRuntime = await loadPrivateRuntime()
    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: `habit heartbeat fired by ${triggerSource}`,
      triggerSource,
      budgetClass: "scheduled",
      idempotencyKey: `habit:slugger:heartbeat:${triggerSource}:2026-11-10T04:00:00.000Z`,
      originRefs,
    }), { ...policyDeps(), evaluatePolicy: undefined })

    expect(decision).toMatchObject({ result: "allow", executable: true, reason: "verified daemon habit", triggerSource })
  })

  it.each([
    ["no daemon source", "habit-cron", habitRefs("cron", { kind: "sense", id: "cli" })],
    ["a trigger source that does not match its trigger", "habit-manual", habitRefs("cron", { kind: "daemon-entry", id: "habit-scheduler" })],
    ["an unknown trigger", "habit-whenever", habitRefs("whenever", { kind: "daemon-entry", id: "habit-scheduler" })],
    ["no occurrence", "habit-cron", habitRefs("cron", { kind: "daemon-entry", id: "habit-scheduler" }).filter((ref) => ref.kind !== "habit-occurrence")],
    ["an empty habit name", "habit-cron", habitRefs("cron", { kind: "daemon-entry", id: "habit-scheduler" }).map((ref) => (ref.kind === "habit" ? { ...ref, id: " " } : ref))],
    ["no trigger ref", "habit-cron", habitRefs("cron", { kind: "daemon-entry", id: "habit-scheduler" }).filter((ref) => ref.kind !== "habit-trigger")],
  ])("keeps habit private wakes with %s denied by default", async (_label, triggerSource, originRefs) => {
    const privateRuntime = await loadPrivateRuntime()
    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "spoofed habit wake",
      triggerSource,
      idempotencyKey: `habit:slugger:spoofed:${_label}`,
      originRefs,
    }), { ...policyDeps(), evaluatePolicy: undefined })

    expect(decision).toMatchObject({ result: "deny", executable: false, deniedReason: "default policy deny" })
  })

  it("keeps spoofed await private wakes denied by default", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "await scheduler without scheduler provenance",
      triggerSource: "await-scheduler",
      idempotencyKey: "await:slugger:hey_export:spoofed",
      originRefs: [
        { kind: "await", id: "hey_export" },
      ],
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "default policy deny",
    })
  })

  it.each([
    ["overdue", { kind: "daemon-entry", id: "habit-scheduler" }],
    ["cron", { kind: "daemon-entry", id: "habit-scheduler" }],
    ["poke", { kind: "daemon-command", id: "habit.poke" }],
    ["manual", { kind: "daemon-command", id: "habit.probe" }],
  ] as const)("allows verified daemon habit %s wakes with the default policy", async (trigger, sourceRef) => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()
    const command = buildHabitPrivateWakeCommand({
      agent: "slugger",
      habitName: "housesitter-inbox",
      trigger,
      sourceRef,
      occurrenceId: `${trigger}:first-run:10m`,
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: command.reason,
      triggerSource: command.triggerSource,
      idempotencyKey: command.idempotencyKey,
      budgetClass: command.budgetClass,
      originRefs: command.originRefs,
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "allow",
      executable: true,
      reason: "verified daemon habit",
      triggerSource: `habit-${trigger}`,
    })
  })

  it.each([
    ["no source ref", "habit-overdue", [
      { kind: "habit", id: "heartbeat" },
      { kind: "habit-trigger", id: "overdue" },
      { kind: "habit-occurrence", id: "overdue:first-run:30m" },
    ]],
    ["an unknown source ref", "habit-overdue", [
      { kind: "habit", id: "heartbeat" },
      { kind: "habit-trigger", id: "overdue" },
      { kind: "habit-occurrence", id: "overdue:first-run:30m" },
      { kind: "daemon-command", id: "private.wake" },
    ]],
    ["a trigger ref that differs from the trigger source", "habit-cron", [
      { kind: "habit", id: "heartbeat" },
      { kind: "habit-trigger", id: "overdue" },
      { kind: "habit-occurrence", id: "overdue:first-run:30m" },
      { kind: "daemon-entry", id: "habit-scheduler" },
    ]],
    ["no occurrence ref", "habit-overdue", [
      { kind: "habit", id: "heartbeat" },
      { kind: "habit-trigger", id: "overdue" },
      { kind: "daemon-entry", id: "habit-scheduler" },
    ]],
    ["a blank habit ref", "habit-overdue", [
      { kind: "habit", id: " " },
      { kind: "habit-trigger", id: "overdue" },
      { kind: "habit-occurrence", id: "overdue:first-run:30m" },
      { kind: "daemon-entry", id: "habit-scheduler" },
    ]],
    ["an empty trigger", "habit-", [
      { kind: "habit", id: "heartbeat" },
      { kind: "habit-trigger", id: "" },
      { kind: "habit-occurrence", id: "overdue:first-run:30m" },
      { kind: "daemon-entry", id: "habit-scheduler" },
    ]],
  ])("keeps habit wakes with %s denied by default", async (_label, triggerSource, originRefs) => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "habit heartbeat fired",
      triggerSource,
      idempotencyKey: `habit:slugger:heartbeat:${triggerSource}:spoofed`,
      budgetClass: "scheduled",
      originRefs,
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "default policy deny",
    })
  })

  it("runs a habit on a later fire after its never-run first attempt was denied under an older credential revision", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const ledgerPath = tempLedgerPath()
    const laneAt = (credentialRevision: string) => vi.fn(async () => ({
      lane: "inner",
      provider: "openai-codex",
      model: "gpt-5.5",
      source: "agent.json",
      credentialRevision,
    }))
    const command = buildHabitPrivateWakeCommand({
      agent: "slugger",
      habitName: "housesitter-inbox",
      trigger: "overdue",
      sourceRef: { kind: "daemon-entry", id: "habit-scheduler" },
      occurrenceId: "overdue:first-run:10m",
    })
    const request = privateTurnRequest({
      origin: "daemon.private.wake",
      reason: command.reason,
      triggerSource: command.triggerSource,
      idempotencyKey: command.idempotencyKey,
      budgetClass: command.budgetClass,
      originRefs: command.originRefs,
    })

    const denied = await privateRuntime.requestPrivateTurnDecision(request, policyDeps({
      ledgerPath,
      resolveProviderLane: laneAt("cred_before_upgrade"),
      evaluatePolicy: vi.fn(async () => ({
        result: "deny",
        reason: "private runtime policy denies by default",
        deniedReason: "default policy deny",
      })),
    }))
    const laterFire = await privateRuntime.requestPrivateTurnDecision(request, policyDeps({
      ledgerPath,
      resolveProviderLane: laneAt("cred_after_refresh"),
      evaluatePolicy: undefined,
    }))
    const repeatFire = await privateRuntime.requestPrivateTurnDecision(request, policyDeps({
      ledgerPath,
      resolveProviderLane: laneAt("cred_after_refresh"),
      evaluatePolicy: undefined,
    }))
    const otherRevisionFire = await privateRuntime.requestPrivateTurnDecision(request, policyDeps({
      ledgerPath,
      resolveProviderLane: laneAt("cred_much_later"),
      evaluatePolicy: undefined,
    }))

    expect(denied).toMatchObject({ result: "deny", executable: false, deniedReason: "default policy deny" })
    expect(laterFire).toMatchObject({
      result: "allow",
      executable: true,
      reason: "verified daemon habit",
      idempotencyKey: "habit:slugger:housesitter-inbox:overdue:overdue:first-run:10m",
    })
    expect(laterFire.duplicateOf).toBeUndefined()
    expect(laterFire.requestFingerprint).not.toBe(denied.requestFingerprint)
    expect(repeatFire).toMatchObject({
      executable: false,
      deniedReason: "duplicate private-turn decision already recorded",
      duplicateOf: laterFire.receiptId,
    })
    expect(otherRevisionFire).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "idempotency-key fingerprint mismatch",
      duplicateOf: laterFire.receiptId,
    })
    expect(readLedger(ledgerPath).map((row) => [row.result, row.executable])).toEqual([
      ["deny", false],
      ["allow", true],
      ["deny", false],
    ])
  })

  it("keeps spoofed external-event private wakes denied by default", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "external event without daemon provenance",
      triggerSource: "external-event",
      idempotencyKey: "external-event:slugger:spoofed",
      originRefs: [
        { kind: "external-event", id: "spoofed" },
      ],
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "default policy deny",
    })
  })

  it("denies external-event wakes when daemon provenance names a different command", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "external event with wrong daemon provenance",
      triggerSource: "external-event",
      idempotencyKey: "external-event:slugger:wrong-daemon-command",
      originRefs: [
        { kind: "external-event", id: "feedback-1", source: "app-store-connect", eventType: "feedback.created" },
        { kind: "daemon-command", id: "message.send" },
      ],
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "default policy deny",
    })
  })

  it("denies external-event wakes when the provider event id is empty", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "external event with empty provider id",
      triggerSource: "external-event",
      idempotencyKey: "external-event:slugger:empty-provider-id",
      originRefs: [
        { kind: "external-event", id: "" },
        { kind: "daemon-command", id: "external.event.submit" },
      ],
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "default policy deny",
    })
  })

  it("denies external-event wakes without origin refs", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps()

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      origin: "daemon.private.wake",
      reason: "external event without origin refs",
      triggerSource: "external-event",
      idempotencyKey: "external-event:slugger:no-origin-refs",
      originRefs: undefined,
    }), { ...deps, evaluatePolicy: undefined })

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "default policy deny",
    })
  })

  it("resolves provider metadata from the configured lane and ignores request-supplied provider/model", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      resolveProviderLane: vi.fn(async () => ({
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        source: "agent.json",
        credentialRevision: "cred_openai_codex",
      })),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      provider: "minimax",
      model: "abab6.5s-chat",
      providerLane: "inner",
    }), deps)

    expect(deps.resolveProviderLane).toHaveBeenCalledWith("slugger", "inner")
    expect(decision.providerLane).toMatchObject({
      lane: "inner",
      provider: "openai-codex",
      model: "gpt-5.5",
      source: "agent.json",
    })
    expect(decision.providerLane.provider).not.toBe("minimax")
    expect(decision.providerLane.model).not.toBe("abab6.5s-chat")
    expect(deps.readProviderCredentialPool).not.toHaveBeenCalled()
    expect(deps.pingProvider).not.toHaveBeenCalled()
  })

  it("resolves lane metadata from agent.json without provider credential or ping probes", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const bundlesRoot = tempBundlesRoot()
    writeAgentBundle(bundlesRoot)
    const revisions = cacheTestProviderCredentials()
    const deps = policyDeps({
      bundlesRoot,
      resolveProviderLane: undefined,
      evaluatePolicy: vi.fn(async () => ({ result: "deny", deniedReason: "coverage deny" })),
      now: () => new Date("2026-07-03T20:00:00.000Z"),
    })

    const inner = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "configured-inner",
      originRefs: undefined,
    }), deps)
    const outward = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "configured-outward",
      providerLane: "outward",
    }), deps)

    expect(inner).toMatchObject({
      result: "deny",
      reason: "manual habit poke",
      deniedReason: "coverage deny",
      providerLane: {
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        credentialRevision: revisions.openaiRevision,
      },
      originRefs: [],
    })
    expect(outward.providerLane).toMatchObject({
      lane: "outward",
      provider: "minimax",
      model: "MiniMax-M2.5",
      credentialRevision: revisions.minimaxRevision,
    })
    expect(deps.pingProvider).not.toHaveBeenCalled()
  })

  it("fails closed when cached provider credentials are unavailable for the configured lane", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const bundlesRoot = tempBundlesRoot()
    writeAgentBundle(bundlesRoot)
    resetProviderCredentialCache()
    const deps = policyDeps({
      bundlesRoot,
      resolveProviderLane: undefined,
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "should not run" })),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "configured-missing-credential-revision",
    }), deps)

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      denialCode: "provider_lane_unavailable",
      deniedReason: "provider lane resolution failed",
      providerLane: {
        lane: "inner",
        provider: "unconfigured",
        model: "-",
      },
    })
    expect(decision.reason).toContain("credential revision unavailable")
    expect(deps.evaluatePolicy).not.toHaveBeenCalled()
  })

  it("fails closed when provider lane resolution fails", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      resolveProviderLane: vi.fn(async () => Promise.reject("agent.json missing provider lane")),
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "should not run" })),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      denialCode: "provider_lane_unavailable",
      reason: "agent.json missing provider lane",
      deniedReason: "provider lane resolution failed",
      providerLane: {
        lane: "inner",
        provider: "unconfigured",
        model: "-",
        source: "agent.json",
      },
    })
    expect(deps.evaluatePolicy).not.toHaveBeenCalled()
    expect(readLedger(deps.ledgerPath as string)).toHaveLength(1)
  })

  it("uses the implicit bundle root when no bundlesRoot override is supplied", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-private-runtime-home-"))
    const previousHome = process.env.HOME
    process.env.HOME = homeDir
    try {
      const bundlesRoot = path.join(homeDir, "AgentBundles")
      writeAgentBundle(bundlesRoot)
      const revisions = cacheTestProviderCredentials()

      expect(privateRuntime.privateTurnLedgerPath("slugger")).toBe(
        path.join(bundlesRoot, "slugger.ouro", "state", "private-runtime", "decisions.jsonl"),
      )

      const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
        idempotencyKey: "implicit-bundle-root",
      }), {
        ledgerPath: tempLedgerPath(),
        now: () => "2026-07-03T20:00:00.000Z",
        evaluatePolicy: vi.fn(async () => ({ result: "deny", deniedReason: "implicit root deny" })),
        emitNervesEvent: vi.fn(),
      })

      expect(decision.providerLane).toMatchObject({
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        credentialRevision: revisions.openaiRevision,
      })
    } finally {
      if (previousHome === undefined) {
        delete process.env.HOME
      } else {
        process.env.HOME = previousHome
      }
    }
  })

  it("keeps provider resolution failures closed for ordinary Error objects", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      resolveProviderLane: vi.fn(async () => Promise.reject(new Error("provider lane boom"))),
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "should not run" })),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "error-provider-lane",
    }), deps)

    expect(decision).toMatchObject({
      result: "deny",
      reason: "provider lane boom",
      deniedReason: "provider lane resolution failed",
      denialCode: "provider_lane_unavailable",
      executable: false,
    })
  })

  it("keeps policy evaluator failures permanent after provider resolution succeeds", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn(async () => Promise.reject(new Error("policy evaluator boom"))),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "policy-evaluator-error",
    }), deps)

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      reason: "policy evaluator boom",
      deniedReason: "private runtime policy evaluation failed",
      providerLane: {
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
      },
    })
    expect(decision.denialCode).toBeUndefined()
  })

  it("keeps non-Error policy evaluator failures permanent", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "policy-evaluator-string-error",
    }), policyDeps({
      evaluatePolicy: vi.fn(async () => Promise.reject("string policy failure")),
    }))

    expect(decision).toMatchObject({
      result: "deny",
      executable: false,
      reason: "string policy failure",
      deniedReason: "private runtime policy evaluation failed",
    })
    expect(decision.denialCode).toBeUndefined()
  })

  it("derives idempotency and fallback denied reasons without test event doubles", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const { idempotencyKey: _omitted, ...requestWithoutKey } = privateTurnRequest({
      originRefs: undefined,
    })
    const deps = {
      ledgerPath: tempLedgerPath(),
      resolveProviderLane: vi.fn(async () => ({
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        source: "agent.json",
      })),
      evaluatePolicy: vi.fn(async () => ({ result: "deny", reason: "policy denied without explicit deniedReason" })),
    }

    const decision = await privateRuntime.requestPrivateTurnDecision(requestWithoutKey, deps)

    expect(decision).toMatchObject({
      result: "deny",
      reason: "policy denied without explicit deniedReason",
      deniedReason: "policy denied without explicit deniedReason",
      executable: false,
      originRefs: [],
    })
    expect(decision.idempotencyKey).toMatch(/^ptk_[0-9a-f]{64}$/)
    expect(decision.decidedAt).toMatch(/^\d{4}-\d{2}-\d{2}T/)
  })

  it("uses the built-in event emitter and default ledger path when no test doubles are supplied", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const bundlesRoot = tempBundlesRoot()
    const expectedLedgerPath = path.join(bundlesRoot, "slugger.ouro", "state", "private-runtime", "decisions.jsonl")
    const deps = {
      bundlesRoot,
      now: () => new Date("2026-07-03T20:00:00.000Z"),
      resolveProviderLane: vi.fn(async () => ({
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        source: "agent.json",
      })),
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "default ledger path coverage" })),
    }

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "default-ledger-path",
    }), deps)

    expect(decision).toMatchObject({
      result: "allow",
      executable: true,
      ledgerLocator: { path: expectedLedgerPath, line: 1 },
    })
    expect(readLedger(expectedLedgerPath)).toMatchObject([
      {
        receiptId: decision.receiptId,
        ledgerLocator: { path: expectedLedgerPath, line: 1 },
      },
    ])
  })

  it("records explicit allow decisions before returning an executable receipt", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "manual operator-approved habit poke" })),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)
    const ledgerRows = readLedger(deps.ledgerPath as string)

    expect(decision).toMatchObject({
      result: "allow",
      reason: "manual operator-approved habit poke",
      ledgerLocator: { path: deps.ledgerPath },
    })
    expect(ledgerRows).toHaveLength(1)
    expect(ledgerRows[0]).toMatchObject({
      result: "allow",
      agent: "slugger",
      origin: "habit.poke",
      reason: "manual operator-approved habit poke",
      idempotencyKey: "habit:slugger:heartbeat:manual:2026-07-03T20:00:00.000Z",
      providerLane: {
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
      },
    })
    expect(deps.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      component: "private-runtime",
      event: "private_runtime.decision_recorded",
      level: "info",
      meta: expect.objectContaining({
        agent: "slugger",
        origin: "habit.poke",
        result: "allow",
      }),
    }))
  })

  it("reads empty ledgers and preserves supplied direct-record receipts", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const ledgerPath = tempLedgerPath()
    fs.writeFileSync(ledgerPath, "", "utf-8")
    const directDecision = {
      schemaVersion: 1,
      receiptId: "ptrr_supplied",
      agent: "slugger",
      origin: "habit.poke",
      reason: "direct record coverage",
      providerLane: {
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        source: "agent.json",
      },
      triggerSource: "manual",
      idempotencyKey: "direct-record",
      budgetClass: "interactive",
      originRefs: [],
      requestFingerprint: "ptr_direct",
      result: "deny",
      executable: false,
      decidedAt: "2026-07-03T20:00:00.000Z",
      ledgerLocator: { path: "" },
      deniedReason: "direct deny",
    }

    expect(privateRuntime.readPrivateTurnLedger(ledgerPath)).toEqual([])
    const recorded = privateRuntime.recordPrivateTurnDecision(directDecision, {
      ledgerPath,
      emitNervesEvent: vi.fn(),
    })
    const classified = privateRuntime.recordPrivateTurnDecision({
      ...directDecision,
      denialCode: "provider_lane_unavailable",
    }, { ledgerPath, emitNervesEvent: vi.fn() })

    expect(recorded).toMatchObject({
      receiptId: "ptrr_supplied",
      ledgerLocator: { path: ledgerPath, line: 1 },
    })
    expect(classified).toMatchObject({ denialCode: "provider_lane_unavailable", ledgerLocator: { line: 2 } })
    expect(privateRuntime.readPrivateTurnLedger(ledgerPath)).toMatchObject([
      {
        receiptId: "ptrr_supplied",
        ledgerLocator: { path: ledgerPath, line: 1 },
      },
      {
        denialCode: "provider_lane_unavailable",
        ledgerLocator: { path: ledgerPath, line: 2 },
      },
    ])
  })

  it("fails closed when an allow decision cannot be written to the durable ledger", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      ledgerPath: path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-private-runtime-readonly-")), "missing", "decisions.jsonl"),
      resolveProviderLane: vi.fn(async () => Promise.reject(new Error("provider unavailable"))),
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "manual operator-approved habit poke" })),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)

    expect(decision).toMatchObject({
      result: "deny",
      deniedReason: "ledger write failed",
      executable: false,
    })
    expect(decision.denialCode).toBeUndefined()
    expect(readLedger(deps.ledgerPath as string)).toHaveLength(0)
    expect(deps.readProviderCredentialPool).not.toHaveBeenCalled()
    expect(deps.pingProvider).not.toHaveBeenCalled()
    expect(deps.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      component: "private-runtime",
      event: "private_runtime.decision_record_failed",
      level: "error",
    }))
  })

  it("fails closed with the built-in event emitter when ledger write fails", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = {
      ledgerPath: path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-private-runtime-readonly-")), "missing", "decisions.jsonl"),
      now: () => "2026-07-03T20:00:00.000Z",
      resolveProviderLane: vi.fn(async () => ({
        lane: "inner",
        provider: "openai-codex",
        model: "gpt-5.5",
        source: "agent.json",
      })),
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "manual operator-approved habit poke" })),
    }

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "built-in-failed-write",
    }), deps)

    expect(decision).toMatchObject({
      result: "deny",
      deniedReason: "ledger write failed",
      executable: false,
    })
    expect(readLedger(deps.ledgerPath)).toHaveLength(0)
  })

  it("fails closed when existing ledger state is malformed", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const ledgerPath = tempLedgerPath()
    fs.writeFileSync(ledgerPath, "{not-json}\n", "utf-8")
    const deps = policyDeps({
      ledgerPath,
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "manual operator-approved habit poke" })),
    })

    const decision = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({
      idempotencyKey: "malformed-ledger-row",
    }), deps)

    expect(decision).toMatchObject({
      result: "deny",
      deniedReason: "ledger write failed",
      executable: false,
    })
    expect(decision.error).toContain("JSON")
    expect(fs.readFileSync(ledgerPath, "utf-8")).toBe("{not-json}\n")
  })

  it("collapses concurrent same-key same-fingerprint decisions into one ledger receipt", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "duplicate-safe" })),
    })
    const request = privateTurnRequest()

    const decisions = await Promise.all([
      privateRuntime.requestPrivateTurnDecision(request, deps),
      privateRuntime.requestPrivateTurnDecision({ ...request }, deps),
      privateRuntime.requestPrivateTurnDecision({ ...request }, deps),
    ])

    expect(new Set(decisions.map((decision: Record<string, unknown>) => decision.receiptId)).size).toBe(1)
    expect(decisions.filter((decision: Record<string, unknown>) => decision.executable === true)).toHaveLength(1)
    const duplicateDecisions = decisions.filter((decision: Record<string, unknown>) => decision.executable === false)
    expect(duplicateDecisions).toHaveLength(2)
    expect(duplicateDecisions).toEqual([
      expect.objectContaining({
        result: "allow",
        deniedReason: "duplicate private-turn decision already recorded",
        duplicateOf: decisions.find((decision: Record<string, unknown>) => decision.executable === true)?.receiptId,
      }),
      expect.objectContaining({
        result: "allow",
        deniedReason: "duplicate private-turn decision already recorded",
        duplicateOf: decisions.find((decision: Record<string, unknown>) => decision.executable === true)?.receiptId,
      }),
    ])
    expect(readLedger(deps.ledgerPath as string)).toHaveLength(1)
    expect(deps.pingProvider).not.toHaveBeenCalled()
  })

  it("collapses duplicate same-key same-fingerprint denies into the prior parked decision", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn(async () => ({ result: "deny", reason: "wait", deniedReason: "wait" })),
    })

    const first = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)
    const second = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)

    expect(first).toMatchObject({ result: "deny", executable: false, deniedReason: "wait" })
    expect(second).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "wait",
      receiptId: first.receiptId,
    })
    expect(readLedger(deps.ledgerPath as string)).toHaveLength(1)
  })

  it("records the first executable allow after an earlier deny for the same request", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn()
        .mockResolvedValueOnce({ result: "deny", reason: "wait", deniedReason: "wait" })
        .mockResolvedValueOnce({ result: "allow", reason: "operator-approved" }),
    })

    const first = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)
    const second = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)

    expect(first).toMatchObject({ result: "deny", executable: false, deniedReason: "wait" })
    expect(second).toMatchObject({ result: "allow", executable: true })
    const ledgerRows = readLedger(deps.ledgerPath as string)
    expect(ledgerRows).toHaveLength(2)
    expect(ledgerRows.map((row) => row.result)).toEqual(["deny", "allow"])
  })

  it("records refreshed deny reasons before any executable receipt exists", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn()
        .mockResolvedValueOnce({ result: "deny", reason: "wait", deniedReason: "wait" })
        .mockResolvedValueOnce({ result: "deny", reason: "still waiting", deniedReason: "still waiting" }),
    })

    const first = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)
    const second = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)

    expect(first).toMatchObject({ result: "deny", executable: false, deniedReason: "wait" })
    expect(second).toMatchObject({ result: "deny", executable: false, deniedReason: "still waiting" })
    const ledgerRows = readLedger(deps.ledgerPath as string)
    expect(ledgerRows).toHaveLength(2)
    expect(ledgerRows.map((row) => row.deniedReason)).toEqual(["wait", "still waiting"])
  })

  it("rejects same-key different-fingerprint decisions without overwriting the original receipt", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn()
        .mockResolvedValueOnce({ result: "allow", reason: "operator-approved" })
        .mockResolvedValueOnce({ result: "deny", deniedReason: "provider lane resolution failed", denialCode: "provider_lane_unavailable" }),
    })

    const first = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)
    const second = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest({ reason: "different work" }), deps)

    expect(first.result).toBe("allow")
    expect(second).toMatchObject({
      result: "deny",
      deniedReason: "idempotency-key fingerprint mismatch",
      idempotencyKey: first.idempotencyKey,
    })
    expect(second.denialCode).toBeUndefined()
    const ledgerRows = readLedger(deps.ledgerPath as string)
    expect(ledgerRows).toHaveLength(2)
    expect(ledgerRows[0].requestFingerprint).toBe(first.requestFingerprint)
    expect(ledgerRows[1]).toMatchObject({
      result: "deny",
      deniedReason: "idempotency-key fingerprint mismatch",
    })
  })

  it("keeps the original idempotency fingerprint authoritative after mismatch rows", async () => {
    const privateRuntime = await loadPrivateRuntime()
    const deps = policyDeps({
      evaluatePolicy: vi.fn(async () => ({ result: "allow", reason: "operator-approved" })),
    })

    const first = await privateRuntime.requestPrivateTurnDecision(privateTurnRequest(), deps)
    const mismatchedRequest = privateTurnRequest({ reason: "different work" })
    const mismatch = await privateRuntime.requestPrivateTurnDecision(mismatchedRequest, deps)
    const retry = await privateRuntime.requestPrivateTurnDecision(mismatchedRequest, deps)

    expect(first).toMatchObject({ result: "allow", executable: true })
    expect(mismatch).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "idempotency-key fingerprint mismatch",
      duplicateOf: first.receiptId,
    })
    expect(retry).toMatchObject({
      result: "deny",
      executable: false,
      deniedReason: "idempotency-key fingerprint mismatch",
      duplicateOf: first.receiptId,
    })
    const mismatchedFingerprint = privateRuntime.createPrivateTurnRequestFingerprint(mismatchedRequest)
    const ledgerRows = readLedger(deps.ledgerPath as string)
    expect(ledgerRows.filter((row) => row.requestFingerprint === mismatchedFingerprint && row.executable === true)).toHaveLength(0)
  })
})
