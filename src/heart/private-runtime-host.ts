import { EventEmitter } from "node:events"
import type { ChildProcess } from "node:child_process"
import { emitNervesEvent } from "../nerves/runtime"
import type { PrivateRuntimeWorkerController } from "../senses/private-runtime-worker"
import { runAsAgent } from "./identity"
import { runBesideTurnQueue } from "./turn-execution-lease"

export interface PrivateRuntimeDispatchResult {
  type: "ouro.privateRuntimeDispatchResult"
  dispatchId: string
  ok: boolean
  error?: string
}

function safeDispatchError(error: unknown): string {
  const message = error instanceof Error ? error.message : String(error)
  if (message.startsWith("[agent-runnable]")) return "[agent-runnable] Private-runtime work failed; inspect the agent's redacted runtime diagnostics and run the indicated repair."
  if (message.startsWith("[human-required]")) return "[human-required] Private-runtime work needs human repair; inspect the agent's redacted runtime diagnostics."
  if (message.startsWith("[human-choice]")) return "[human-choice] Private-runtime work needs an explicit human decision; inspect the agent's redacted runtime diagnostics."
  return "private-runtime worker failed; inspect the worker's redacted runtime diagnostics"
}

/** Hands the daemon's messages to a private-runtime worker and reports each acknowledged one's result. Never rejects. */
export function createPrivateRuntimeMessageHandler(options: {
  agentName: string
  worker: PrivateRuntimeWorkerController
  reply: (result: PrivateRuntimeDispatchResult) => void
}): (message: unknown) => Promise<void> {
  const { agentName, worker, reply } = options
  const readinessPendingDispatchIds = new Set<string>()
  const cancelledReadinessDispatchIds = new Set<string>()
  return async (message: unknown): Promise<void> => {
    /* v8 ignore next -- callers pass only objects @preserve */
    const envelope = message && typeof message === "object" ? message as {
      type?: unknown
      dispatchId?: unknown
      externalEvent?: { source?: unknown }
    } : null
    if (envelope?.type === "ouro.privateRuntimeDispatchCancel" && typeof envelope.dispatchId === "string") {
      if (readinessPendingDispatchIds.has(envelope.dispatchId)) cancelledReadinessDispatchIds.add(envelope.dispatchId)
      else worker.cancelMessage(envelope.dispatchId)
      return
    }
    const dispatchId = typeof envelope?.dispatchId === "string" ? envelope.dispatchId : null
    try {
      if (typeof envelope?.externalEvent?.source === "string") {
        if (dispatchId) readinessPendingDispatchIds.add(dispatchId)
        const { productEventSource } = await import("./product/active")
        await productEventSource(agentName, envelope.externalEvent.source)?.ready(agentName)
        if (dispatchId) readinessPendingDispatchIds.delete(dispatchId)
        if (dispatchId && cancelledReadinessDispatchIds.delete(dispatchId)) return
      }
      await worker.handleMessage(message)
      if (dispatchId) reply({ type: "ouro.privateRuntimeDispatchResult", dispatchId, ok: true })
    } catch (error) {
      if (dispatchId) {
        reply({ type: "ouro.privateRuntimeDispatchResult", dispatchId, ok: false, error: safeDispatchError(error) })
        return
      }
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.private_runtime_dispatch_error",
        message: "private-runtime work message failed",
        meta: { agentName, error: error instanceof Error ? error.message : String(error) },
      })
    } finally {
      if (dispatchId) {
        readinessPendingDispatchIds.delete(dispatchId)
        cancelledReadinessDispatchIds.delete(dispatchId)
      }
    }
  }
}

/**
 * An agent's private-runtime worker, run inside the daemon. On a small machine a second Node process beside the daemon
 * (and the Desk server it starts for itself) can leave too little memory for anything else to run. The daemon already
 * runs chat turns, so it has everything loaded.
 *
 * It answers to the parts of ChildProcess the process manager uses, and has no pid. Its turns keep their own agent name
 * and stay out of the daemon's turn queue, so a chat never waits for a background job.
 */
export function startPrivateRuntimeInProcess(agentName: string): ChildProcess {
  const events = new EventEmitter()
  const stop = new AbortController()
  let running = 0
  let exited = false
  const exit = (code: number | null, signal: NodeJS.Signals | null): void => {
    if (exited) return
    exited = true
    child.connected = false
    events.emit("exit", code, signal)
  }

  const handler = (async () => {
    const [{ createPrivateRuntimeWorker }, { runPrivateRuntimeTurn }, { getPrivateRuntimePendingDir, hasPendingMessages }] = await Promise.all([
      import("../senses/private-runtime-worker"),
      import("../senses/private-runtime"),
      import("../mind/pending"),
    ])
    const worker = createPrivateRuntimeWorker(
      (options) => runPrivateRuntimeTurn({ ...options, signal: stop.signal }),
      /* v8 ignore next -- only a habit names its own folder; the worker's habit tests cover that @preserve */
      (pendingDir) => hasPendingMessages(pendingDir ?? getPrivateRuntimePendingDir(agentName)),
    )
    return createPrivateRuntimeMessageHandler({
      agentName,
      worker,
      reply: (result) => { if (!exited) events.emit("message", result) },
    })
  })()
  handler.catch((error: unknown) => {
    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.entry_error",
      message: "private runtime could not start inside the daemon",
      meta: { entry: "private-runtime", agentName, error: String(error) },
    })
    exit(1, null)
  })

  const child = Object.assign(events, {
    connected: true,
    send(message: unknown, sent?: (error: Error | null) => void): boolean {
      running += 1
      void handler
        .then((handle) => runAsAgent(agentName, () => runBesideTurnQueue(() => handle(message))))
        .catch(() => undefined) // a failed start has been reported above
        .finally(() => {
          running -= 1
          if (stop.signal.aborted && running === 0) exit(0, null)
        })
      sent?.(null)
      return true
    },
    kill(signal: NodeJS.Signals = "SIGTERM"): boolean {
      stop.abort(new Error("the daemon is stopping its private runtime"))
      if (signal === "SIGKILL") setImmediate(() => exit(null, "SIGKILL"))
      else if (running === 0) setImmediate(() => exit(0, null))
      return true
    },
  })
  emitNervesEvent({
    component: "senses",
    event: "senses.entry_boot",
    message: "starting private runtime inside the daemon",
    meta: { entry: "private-runtime", agentName, inProcess: true },
  })
  return child as unknown as ChildProcess
}
