import type { ChildProcess } from "node:child_process"

import { onTestFinished } from "vitest"

import { createPhaseTimer } from "./phase-timer"

export async function waitForApprovalWorker(child: ChildProcess, label: string, signal: AbortSignal): Promise<string> {
  const phases = createPhaseTimer(child.pid === undefined ? label : `${label} (pid ${child.pid})`)
  phases.enter("worker startup")
  let failure: Error | undefined
  const closed = new Promise<void>(resolve => {
    child.once("error", error => {
      failure = error
      if (child.pid === undefined) resolve()
    })
    child.once("close", () => resolve())
  })
  child.on("message", step => { if (typeof step === "string") phases.enter(step) })
  let stdout = ""
  let stderr = ""
  child.stdout?.on("data", chunk => { stdout += chunk })
  child.stderr?.on("data", chunk => { stderr += chunk })
  // Vitest aborts the test before reporting its timeout, even if the worker is
  // stuck in synchronous code. Stop it before it can write into the next test.
  const stop = () => {
    if (child.pid !== undefined && child.exitCode === null && child.signalCode === null && !child.killed) child.kill("SIGKILL")
  }
  const abort = () => { phases.annotate(signal.reason); stop() }
  if (signal.aborted) abort()
  else signal.addEventListener("abort", abort, { once: true })
  onTestFinished(() => { stop(); return closed })
  await closed
  signal.removeEventListener("abort", abort)
  signal.throwIfAborted()
  if (failure) throw phases.annotate(failure)
  const line = stdout.trim().split("\n").at(-1)
  if (child.exitCode !== 0 || !line) {
    throw phases.annotate(new Error(`worker exited ${child.signalCode ?? child.exitCode}: ${stderr}`))
  }
  return line
}
