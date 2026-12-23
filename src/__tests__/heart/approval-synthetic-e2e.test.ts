import { spawn } from "node:child_process"
import { tmpdir } from "node:os"
import { join } from "node:path"

import { afterEach, describe, expect, it } from "vitest"

import { openApprovalStore } from "../../heart/approval-store"
import { createApprovalWorkerBuild, runSyntheticApprovalScenario, syntheticApprovalProductionSeams, waitForApprovalWorker } from "../fixtures/synthetic-approval-harness"
import {
  DOCKER_RESTART,
  countTerminalPairs,
  readJournal,
  readNdjson,
  readProviderMessages,
  remember,
  removeRememberedRoots,
  type DeliveryEntry,
  type ProviderEntry,
  type TraceEntry,
} from "../fixtures/synthetic-approval-readers"

// The crash and restart matrix is in approval-synthetic-crash-*.test.ts.
afterEach(removeRememberedRoots)

describe("synthetic approval vertical slice", { timeout: 20_000 }, () => {
  it("is explicitly wired to the real production approval and same-loop continuation seams", () => {
    expect(syntheticApprovalProductionSeams).toEqual(expect.objectContaining({
      runAgent: expect.any(Function),
      openApprovalStore,
      commitApprovalProposal: expect.any(Function),
      coordinateApprovalDecision: expect.any(Function),
      executeApprovalDecision: expect.any(Function),
      resumeApprovalContinuation: expect.any(Function),
    }))
  })

  it("protects the exact Docker restart independently of low-risk classification and suspends before execution", async () => {
    const artifacts = remember(await runSyntheticApprovalScenario({ command: DOCKER_RESTART }))
    const trace = readNdjson<TraceEntry>(artifacts.traceLogPath)

    expect(artifacts.initialOutcome).toBe("suspended")
    expect(trace).toContainEqual(expect.objectContaining({ type: "classification", detail: "required:low" }))
    expect(trace).toContainEqual(expect.objectContaining({ type: "proposal_suspended" }))
    expect(trace.some((entry) => entry.type === "handler_start")).toBe(false)
    expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
  })

  it.each([
    ["malformed JSON", "{\"command\":"],
    ["missing required", "{}"],
    ["wrong type", "{\"command\":7}"],
    ["extra property", "{\"command\":\"docker restart calibre-web\",\"force\":true}"],
    ["non-object", "[\"docker restart calibre-web\"]"],
  ])("rejects %s arguments at the pre-proposal advertised-schema boundary", async (_label, argumentsJson) => {
    const artifacts = remember(await runSyntheticApprovalScenario({ command: DOCKER_RESTART, argumentsJson }))

    expect(artifacts).toMatchObject({ initialOutcome: "rejected", rejectionAt: "pre_proposal_schema", approvalId: null })
    expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
    expect(readNdjson<TraceEntry>(artifacts.traceLogPath).some((entry) => entry.type === "attempted_committed")).toBe(false)
  })

  it.each([
    ["missing required", "require_missing_property"],
    ["wrong type", "wrong_command_type"],
    ["extra property", "treat_command_as_extra"],
  ] as const)("fails closed when the live schema makes frozen arguments %s before attempted", async (_label, liveSchemaMutation) => {
    const artifacts = remember(await runSyntheticApprovalScenario({ command: DOCKER_RESTART, decision: "approve", liveSchemaMutation }))
    const trace = readNdjson<TraceEntry>(artifacts.traceLogPath)

    expect(readJournal(artifacts)?.state).toBe("drifted")
    expect(trace.some((entry) => entry.type === "attempted_committed" || entry.type === "handler_start")).toBe(false)
    expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
  })

  it.each(["non_object_arguments", "malformed_record_json"] as const)(
    "rejects structural journal corruption (%s) before claim/revalidation",
    async (corruptJournalAfterProposal) => {
      const artifacts = remember(await runSyntheticApprovalScenario({ command: DOCKER_RESTART, decision: "approve", corruptJournalAfterProposal }))
      const trace = readNdjson<TraceEntry>(artifacts.traceLogPath)

      expect(artifacts.runErrorCode).toMatch(/corrupt_record|invalid_arguments/)
      expect(trace.some((entry) => entry.type === "attempted_committed" || entry.type === "handler_start")).toBe(false)
      expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
    },
  )

  it("rejects a protected mixed batch before any handler runs", async () => {
    const artifacts = remember(await runSyntheticApprovalScenario({
      batch: [
        { name: "shell", argumentsJson: JSON.stringify({ command: DOCKER_RESTART }) },
        { name: "read_file", argumentsJson: JSON.stringify({ path: "/tmp/harmless" }) },
      ],
    }))

    expect(artifacts).toMatchObject({ initialOutcome: "rejected", rejectionAt: "protected_batch", approvalId: null })
    expect(readNdjson<TraceEntry>(artifacts.traceLogPath).some((entry) => entry.type === "handler_start")).toBe(false)
    expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
  })

  it("approves after delay in a fresh process and resumes the existing provider loop exactly once", async () => {
    const artifacts = remember(await runSyntheticApprovalScenario({
      command: DOCKER_RESTART,
      decision: "approve",
      delayMs: 60_000,
      restartBeforeDecision: true,
      handlerMode: "non_idempotent",
    }))
    const trace = readNdjson<TraceEntry>(artifacts.traceLogPath)
    const effects = readNdjson(artifacts.effectsLogPath)
    const providers = readNdjson<ProviderEntry>(artifacts.providerLogPath)
    const deliveries = readNdjson<DeliveryEntry>(artifacts.deliveryLogPath)
    const messages = readProviderMessages(artifacts)

    expect(artifacts.decisionPids).toHaveLength(1)
    expect(artifacts.decisionPids[0]).not.toBe(artifacts.originPid)
    expect(readJournal(artifacts)?.state).toBe("succeeded")
    expect(effects).toHaveLength(1)
    expect(trace.findIndex((entry) => entry.type === "attempted_committed"))
      .toBeLessThan(trace.findIndex((entry) => entry.type === "handler_start"))
    const origin = providers.filter((entry) => entry.kind === "origin")
    const continuation = providers.filter((entry) => entry.kind === "continuation")
    expect(origin).toHaveLength(1)
    expect(continuation).toHaveLength(1)
    expect(origin[0]).toMatchObject({ invokedBy: "runAgent", approvalId: null })
    expect(continuation[0]).toMatchObject({ invokedBy: "resumeApprovalContinuation", approvalId: artifacts.approvalId })
    expect(continuation[0]!.messages.slice(0, origin[0]!.messages.length)).toEqual(origin[0]!.messages)
    expect(continuation[0]!.messages.filter((message: any) => message.role === "user" && message.content === "restart calibre-web")).toHaveLength(1)
    expect(continuation[0]!.messages.slice(-2)).toEqual([
      expect.objectContaining({ role: "assistant", tool_calls: [expect.objectContaining({ id: "call_restart" })] }),
      expect.objectContaining({ role: "tool", tool_call_id: "call_restart", content: "restarted" }),
    ])
    expect(messages.filter((message: any) => message.role === "user" && message.content === "restart calibre-web")).toHaveLength(1)
    expect(countTerminalPairs(messages)).toBe(1)
    expect(trace.some((entry) => entry.type === "ordinary_orphan_repair" || entry.type === "attempt_retry")).toBe(false)
    expect(deliveries).toEqual([expect.objectContaining({ kind: "provider", text: "calibre-web is back up" })])
    const suspendedAt = trace.find((entry) => entry.type === "proposal_suspended")!.atMs
    const decidedAt = trace.find((entry) => entry.type === "decision_received")!.atMs
    expect(decidedAt - suspendedAt).toBeGreaterThanOrEqual(60_000)
  })

  it("denies after restart with zero execution and one coherent correlated continuation", async () => {
    const artifacts = remember(await runSyntheticApprovalScenario({ command: DOCKER_RESTART, decision: "deny", restartBeforeDecision: true }))
    const messages = readProviderMessages(artifacts)

    expect(readJournal(artifacts)?.state).toBe("denied")
    expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
    expect(readNdjson<ProviderEntry>(artifacts.providerLogPath).filter((entry) => entry.kind === "continuation")).toHaveLength(1)
    expect(countTerminalPairs(messages)).toBe(1)
    expect(readNdjson<DeliveryEntry>(artifacts.deliveryLogPath)).toEqual([
      expect.objectContaining({ kind: "provider", text: "I did not restart calibre-web." }),
    ])
  })

  it("materializes an observable handler failure once and continues the provider with its correlated error", async () => {
    const artifacts = remember(await runSyntheticApprovalScenario({ command: DOCKER_RESTART, decision: "approve", handlerMode: "observable_failure" }))
    const messages = readProviderMessages(artifacts)

    expect(readJournal(artifacts)).toMatchObject({ state: "failed", result: expect.stringContaining("error:") })
    expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
    expect(readNdjson<ProviderEntry>(artifacts.providerLogPath).filter((entry) => entry.kind === "continuation")).toHaveLength(1)
    expect(countTerminalPairs(messages)).toBe(1)
    expect(messages.at(-2)).toEqual(expect.objectContaining({ role: "tool", content: expect.stringContaining("error:") }))
    expect(readNdjson<DeliveryEntry>(artifacts.deliveryLogPath)).toEqual([
      expect.objectContaining({ kind: "provider", text: "calibre-web restart failed safely." }),
    ])
  })

  it("requires two distinct decision claimant processes and permits exactly one winner", async () => {
    const artifacts = remember(await runSyntheticApprovalScenario({
      command: DOCKER_RESTART,
      decision: "approve",
      concurrentDecisionProcesses: 2,
      handlerMode: "non_idempotent",
    }))

    expect(artifacts.decisionPids).toHaveLength(2)
    expect(new Set(artifacts.decisionPids).size).toBe(2)
    expect(artifacts.decisionPids).not.toContain(artifacts.originPid)
    expect(artifacts.callbackOutcomes.filter((outcome) => outcome.accepted)).toHaveLength(1)
    expect(readJournal(artifacts)?.state).toBe("succeeded")
    expect(readNdjson(artifacts.effectsLogPath)).toHaveLength(1)
    expect(readNdjson<ProviderEntry>(artifacts.providerLogPath).filter((entry) => entry.kind === "continuation")).toHaveLength(1)
    expect(countTerminalPairs(readProviderMessages(artifacts))).toBe(1)
  })

  it("fails closed on a changed session head and emits a direct notice", async () => {
    const artifacts = remember(await runSyntheticApprovalScenario({ command: DOCKER_RESTART, decision: "approve", advanceSessionHeadBeforeDecision: true }))
    const deliveries = readNdjson<DeliveryEntry>(artifacts.deliveryLogPath)

    expect(readJournal(artifacts)?.state).toBe("session_head_changed")
    expect(readNdjson(artifacts.effectsLogPath)).toEqual([])
    expect(readNdjson<ProviderEntry>(artifacts.providerLogPath).filter((entry) => entry.kind === "continuation")).toHaveLength(0)
    expect(countTerminalPairs(readProviderMessages(artifacts))).toBe(0)
    expect(deliveries).toEqual([expect.objectContaining({ kind: "direct", text: expect.stringContaining("session changed") })])
  })

  it("preserves the spawn error and phase when a worker has no output streams", async ({ signal }) => {
    const child = spawn(join(tmpdir(), "missing-approval-executable"), { stdio: "ignore" })
    let original: Error | undefined
    child.once("error", error => { original = error })
    const result = waitForApprovalWorker(child, "origin", signal)
    await expect(result).rejects.toMatchObject({ code: "ENOENT", message: expect.stringContaining("worker startup") })
    await expect(result).rejects.toBe(original)
  })

  it("stops a stalled compiler once and fails later scenarios without rebuilding", async () => {
    const controller = new AbortController()
    const timeout = new Error("Test timed out")
    const compilers: ReturnType<typeof spawn>[] = []
    const prepare = createApprovalWorkerBuild(() => {
      const child = spawn(process.execPath, ["-e", `
        process.send("emitting modules")
        process.stdin.resume()
      `], { stdio: ["pipe", "pipe", "pipe", "ipc"] })
      compilers.push(child)
      child.once("message", () => queueMicrotask(() => controller.abort(timeout)))
      return child
    })

    await expect(prepare(controller.signal)).rejects.toBe(timeout)
    expect(timeout.message).toContain("compile worker modules")
    expect(timeout.message).toContain("emitting modules")
    expect(compilers[0]!.signalCode).toBe("SIGKILL")
    await expect(prepare(new AbortController().signal)).rejects.toBe(timeout)
    expect(compilers).toHaveLength(1)
  })

  it("reports the pending approval step and reaps a stuck worker on timeout", async ({ onTestFinished }) => {
    const child = spawn(process.execPath, ["-e", `
      process.send("loading modules")
      process.send("runAgent")
      process.stdin.resume()
    `], { stdio: ["pipe", "pipe", "pipe", "ipc"] })
    onTestFinished(() => { child.stdin?.end() })
    const controller = new AbortController()
    const timeout = new Error("Test timed out")
    const result = waitForApprovalWorker(child, "origin", controller.signal)
    child.on("message", step => { if (step === "runAgent") controller.abort(timeout) })

    await expect(result).rejects.toBe(timeout)
    expect(timeout.message).toContain(`origin (pid ${child.pid})`)
    expect(timeout.message).toContain("latest observed phase runAgent")
    expect(child.signalCode).toBe("SIGKILL")
  })
})
