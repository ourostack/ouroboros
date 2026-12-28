import { AsyncLocalStorage } from "node:async_hooks"
import { EventEmitter } from "node:events"
import * as fs from "node:fs"
import * as path from "node:path"
import type { ChildProcess } from "node:child_process"
import { emitNervesEvent } from "../nerves/runtime"
import type { PrivateRuntimeWorkerController } from "../senses/private-runtime-worker"
import { stopHabitCommands } from "../repertoire/habit-commands"
import { getAgentRoot, runAsAgent } from "./identity"
import { JobCrashedError, runBesideTurnQueue } from "./turn-execution-lease"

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

/** After a daemon died during a job, jobs stay out of the daemon until it has been up this long: the span in which linux-service.ts counts crashes. */
const APART_SECONDS = 600

/** How long a job may take to stop after its own stray error, before only a new daemon can end it. */
const CRASHED_JOB_SECONDS = 30

/** The worker whose job the current code belongs to, however far down its timers and promises. */
const jobWorker = new AsyncLocalStorage<{ crash(error: Error, restartDaemon: () => void): void }>()

/**
 * For the daemon's handlers of errors nothing caught. In a process of its own such an error ended the worker, and a new
 * one took the next job. Inside the daemon the job could wait forever, with every later job behind it, so its worker
 * ends here too. `restartDaemon` runs only if the job won't stop. Does nothing for an error from outside a job.
 */
export function crashJobOfStrayError(error: Error, restartDaemon: () => void): void {
  jobWorker.getStore()?.crash(error, restartDaemon)
}

/** Present while a job runs inside the daemon, so one left behind means the daemon died during it. */
const markPath = (agentName: string): string => path.join(getAgentRoot(agentName), "state", "job-in-daemon")

/** Best effort: a full or read-only disk must not cost the job itself. */
function mark(agentName: string, running: boolean): void {
  try {
    if (running) {
      fs.mkdirSync(path.dirname(markPath(agentName)), { recursive: true })
      fs.writeFileSync(markPath(agentName), "")
    } else {
      fs.rmSync(markPath(agentName), { force: true })
    }
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "senses", event: "senses.private_runtime_mark_error", message: "could not note whether a job is running inside the daemon", meta: { agentName, running, error: String(error) } })
  }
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
 *
 * Null when the last daemon died during a job here and this one is younger than APART_SECONDS. What killed it may do so
 * again, and a service stops restarting a daemon that keeps dying, so the worker then gets a process of its own. A job
 * that ends well there proves nothing about the next one, so only time ends it.
 */
export function startPrivateRuntimeInProcess(agentName: string): ChildProcess | null {
  if (process.uptime() < APART_SECONDS && fs.existsSync(markPath(agentName))) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.private_runtime_kept_apart",
      message: "the daemon died during a background job, so for now they get a process of their own",
      meta: { agentName },
    })
    return null
  }
  const events = new EventEmitter()
  const stop = new AbortController()
  let habitsStopped = Promise.resolve()
  let running = 0
  let exited = false
  let crashed = false
  const exit = (code: number | null, signal: NodeJS.Signals | null): void => {
    if (exited) return
    exited = true
    child.connected = false
    events.emit("exit", code, signal)
  }

  const crash = (error: Error, restartDaemon: () => void): void => {
    if (running === 0 || stop.signal.aborted) return // no job is running, or this one is being stopped
    crashed = true
    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.private_runtime_job_crashed",
      message: "a background job threw an error nothing caught; stopping it and starting a new worker",
      meta: { agentName, error: error.message },
    })
    stop.abort(new JobCrashedError(error.message))
    setTimeout(() => { if (running > 0) restartDaemon() }, CRASHED_JOB_SECONDS * 1000).unref()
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
      undefined,
      stop.signal,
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
      if (!stop.signal.aborted) mark(agentName, true)
      void handler
        .then((handle) => jobWorker.run({ crash }, () => runAsAgent(agentName, () => runBesideTurnQueue(() => handle(message)))))
        .catch(() => undefined) // a failed start has been reported above
        .finally(() => {
          running -= 1
          if (running > 0) return
          if (!stop.signal.aborted || crashed) mark(agentName, false)
          if (stop.signal.aborted) void habitsStopped.then(() => exit(crashed ? 1 : 0, null))
        })
      sent?.(null)
      return true
    },
    kill(signal: NodeJS.Signals = "SIGTERM"): boolean {
      stop.abort(new Error("the daemon is stopping its private runtime"))
      habitsStopped = stopHabitCommands(agentName)
      if (!crashed) mark(agentName, false) // a stop on purpose, even if a job outlasts it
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
