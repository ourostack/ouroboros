import { emitNervesEvent } from "../../nerves/runtime"
import { writeDaemonTombstone } from "./daemon-tombstone"
import { ExternalEventAdoptionError } from "../external-events/router"
import { productAgentAmong, productFor } from "../product/active"
import type { ProductStartup, ProductStartupInput } from "../product/types"

const REDACTED_BOOTSTRAP_STARTUP_ERROR = "container credential bootstrap rejected; recoverable claim retained for reconciliation"
/** Shown when a packaged bundle can't be prepared and the product gave no advice of its own. */
const REDACTED_BUNDLE_PREPARATION_ERROR = "The packaged agent bundle needs attention\n  human-required: roll back to a verified release, or install that release again"
const REDACTED_DAEMON_PREPARATION_ERROR = "provider runtime preparation failed before startup; run `ouro doctor` for diagnosis"
export const PUBLIC_DAEMON_STARTUP_FAILURE_REASON = "startupFailurePublic"

/** A failed start whose message is safe to show the owner as it is. Any other error's message is replaced. */
export class DaemonPreparationFailure extends Error {
  override readonly name = "DaemonPreparationFailure"
}

export function providerReadinessAgents(
  managedAgents: readonly string[],
  requiredAgent: string | undefined,
): string[] {
  const candidate = requiredAgent?.trim()
  if (!candidate || !/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(candidate)) {
    return [...managedAgents]
  }
  return managedAgents.includes(candidate) ? [candidate] : [...managedAgents]
}

export function createProviderReadinessPreparationFailure(issues: ReadonlyArray<{
  summary: string
  reason?: string
  actions: ReadonlyArray<{ actor: string; command: string; label?: string }>
}>): Error {
  const lines = ["Provider checks need attention"]
  for (const issue of issues) {
    lines.push(issue.reason ? `${issue.summary}: ${issue.reason}` : issue.summary)
    lines.push(...issue.actions.map((action) => `  ${action.actor}: ${action.command}${action.label ? ` (${action.label})` : ""}`))
  }
  return new DaemonPreparationFailure(lines.join("\n"))
}

export interface DaemonBootstrapStartupInput {
  preflight?: () => Promise<void> | void
  loadBootstrap: () => Promise<unknown>
  prepareManagedBundle?: () => Promise<void> | void
  prepareDaemon?: () => Promise<void>
  startDaemon: () => Promise<void>
  markStartupFailure: () => void
  exit: (code: number) => void
}

function failDaemonPreparation(input: Pick<DaemonBootstrapStartupInput, "markStartupFailure" | "exit">, error: unknown, fallback: string): false {
  input.markStartupFailure()
  const controlledMessage = error instanceof DaemonPreparationFailure ? error.message : fallback
  failFastDaemonStartup({ exit: input.exit, errorMessage: controlledMessage, eventMessage: controlledMessage })
  return false
}

export function failFastContainerCredentialBootstrapStartup(input: {
  exit: (code: number) => void
}): void {
  failFastDaemonStartup({
    exit: input.exit,
    errorMessage: REDACTED_BOOTSTRAP_STARTUP_ERROR,
    eventMessage: "daemon entrypoint failed before server startup",
  })
}

function failFastDaemonStartup(input: {
  exit: (code: number) => void
  errorMessage: string
  eventMessage: string
}): void {
  const errorMessage = input.errorMessage
  const error = new Error(errorMessage)
  try {
    writeDaemonTombstone(PUBLIC_DAEMON_STARTUP_FAILURE_REASON, error)
  } catch {
    // Exit remains mandatory even if best-effort tombstone reporting fails.
  }
  try {
    emitNervesEvent({
      level: "error",
      component: "daemon",
      event: "daemon.entry_error",
      message: input.eventMessage,
      meta: { error: errorMessage },
    })
  } catch {
    // Exit remains mandatory even if best-effort event reporting fails.
  }
  input.exit(1)
}

export function failFastBundlePreparationStartup(input: { failure: unknown; exit: (code: number) => void }): void {
  const message = input.failure instanceof DaemonPreparationFailure ? input.failure.message : REDACTED_BUNDLE_PREPARATION_ERROR
  failFastDaemonStartup({ exit: input.exit, errorMessage: message, eventMessage: message })
}

const REDACTED_EXTERNAL_EVENTS_ERROR = "External events need attention\n  agent-runnable: read the daemon.external_events_adoption_failed event, fix the external-events folder it names, then restart the daemon"

/** The running product's agent could not take over its other name's external events: stop the start, saying what to fix. */
export function failFastExternalEventsStartup(input: { failure: unknown; exit: (code: number) => void }): void {
  const message = input.failure instanceof ExternalEventAdoptionError ? input.failure.message : REDACTED_EXTERNAL_EVENTS_ERROR
  failFastDaemonStartup({ exit: input.exit, errorMessage: message, eventMessage: message })
}

export async function startDaemonAfterContainerCredentialBootstrap(
  input: DaemonBootstrapStartupInput,
): Promise<boolean> {
  try {
    const preflight = input.preflight?.()
    if (preflight) await preflight
  } catch (error) {
    return failDaemonPreparation(input, error, REDACTED_BUNDLE_PREPARATION_ERROR)
  }
  try {
    await input.loadBootstrap()
  } catch {
    input.markStartupFailure()
    failFastContainerCredentialBootstrapStartup({ exit: input.exit })
    return false
  }
  try {
    const preparation = input.prepareManagedBundle?.()
    if (preparation) await preparation
  } catch (error) {
    return failDaemonPreparation(input, error, REDACTED_BUNDLE_PREPARATION_ERROR)
  }
  try {
    await input.prepareDaemon?.()
  } catch (error) {
    return failDaemonPreparation(input, error, REDACTED_DAEMON_PREPARATION_ERROR)
  }
  await input.startDaemon()
  return true
}

/**
 * The startup of the product that runs this daemon's one managed agent, or null when there is none. A production daemon
 * told to manage a packaged bundle (`--package-managed-agent`) with no product to prepare it refuses to start, since
 * the bundle would boot unprepared.
 */
export function productStartupFor(input: ProductStartupInput): ProductStartup | null {
  const agent = productAgentAmong(input.managedAgents)
  const startup = agent === null ? undefined : productFor(agent)?.startup?.(input)
  if (startup) return startup
  if (input.mode !== "production" || !input.argv.includes("--package-managed-agent")) return null
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.product_startup_missing",
    message: "a package-managed bundle has no product to prepare it",
    meta: { managedAgents: [...input.managedAgents], agent },
  })
  const failure = new DaemonPreparationFailure(REDACTED_BUNDLE_PREPARATION_ERROR)
  return { preflight: () => { throw failure }, prepareManagedBundle: () => { throw failure } }
}
