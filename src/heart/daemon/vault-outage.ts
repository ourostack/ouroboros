import { emitNervesEvent } from "../../nerves/runtime"
import type { ConfigCheckResult } from "./agent-config-check"

export interface ReadinessIssueSummary {
  summary: string
  /** What the provider itself said, when it answered the live check with an error that can't quote a key. Only that: other failures' details can hold paths or tool output. */
  reason?: string
  actions: ReadonlyArray<{ actor: string; command: string; label?: string }>
}

export interface VaultOutageDeps {
  /** One fresh vault read plus provider check for an agent; the daemon never caches credentials on disk. */
  check: (agent: string) => Promise<ConfigCheckResult>
  onDegraded: (agent: string, reason: string) => void
  onRecovered: (agent: string) => void
  /** The vault answered but the provider failed its live check: not a vault outage, so it needs its own repair line. Also called before a start that this failure stops, so the health file can say why. */
  onProviderFailed: (agent: string, reason: string, fix: string | undefined) => void
  /** A main provider failed its live check and one of the agent's own fallbacks answered: turns work, on the backup. */
  onBackup: (agent: string, reason: string, fix: string | undefined, backup: NonNullable<ConfigCheckResult["backup"]>) => void
  schedule?: (run: () => void, delayMs: number) => { unref?: () => void } | undefined
  initialDelayMs?: number
  maxDelayMs?: number
}

const DEFAULT_INITIAL_DELAY_MS = 5_000
const DEFAULT_MAX_DELAY_MS = 5 * 60_000
/** How often a failed main provider is asked again while a backup answers: the hour a turn benches spent credit for (provider-fallback.ts). */
const BACKUP_RECHECK_MS = 60 * 60_000

/**
 * Boot-time provider readiness that tolerates an unreachable vault and a failed provider that has fallbacks. A vault that
 * answers with a rejection (locked, missing, wrong credentials) is still a failure; one that doesn't answer degrades that
 * agent and retries with backoff instead of taking the whole daemon down. So does a main provider that fails while the
 * agent has `providerFallback`: on a backup turns work, and with nothing answering the daemon still has to be up for the
 * owner to be told. An agent with no fallback fails fast.
 */
export async function prepareProviderRuntimeTolerantOfVaultOutage(
  agents: readonly string[],
  deps: VaultOutageDeps,
): Promise<ReadinessIssueSummary[]> {
  const results = await Promise.all(agents.map(async (agent): Promise<ReadinessIssueSummary | null> => {
    const result = await deps.check(agent)
    if (result.ok) return null
    if (result.vaultUnreachable) {
      report(agent, result, deps)
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.vault_unreachable_degraded",
        message: "vault unreachable at startup; daemon stays up in degraded mode and retries with backoff",
        meta: { agent, reason: result.error ?? "vault unreachable" },
      })
      keepChecking(agent, result, deps)
      return null
    }
    if (result.backup || result.backupsFailed) {
      report(agent, result, deps)
      emitNervesEvent({
        level: result.backup ? "warn" : "error",
        component: "daemon",
        event: "daemon.provider_failed_at_start",
        message: result.backup
          ? "a main provider failed its start-up check; the agent starts on its backup"
          : "no provider answered the start-up check; the daemon stays up and keeps asking",
        meta: { agent, reason: result.error, backup: result.backup ?? null },
      })
      keepChecking(agent, result, deps)
      return null
    }
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.provider_readiness_unavailable",
      message: "fresh provider readiness was unavailable before daemon startup",
      meta: { agent },
    })
    if (result.providerFailure) report(agent, result.mayQuoteKey ? { ...result, error: result.issue?.summary } : result, deps, "provider failed its live check")
    if (result.issue) {
      const { summary, detail, actions } = result.issue
      return { summary, actions, ...(result.providerFailure && !result.mayQuoteKey && detail ? { reason: detail } : {}) }
    }
    return {
      summary: `${agent}: provider runtime unavailable`,
      actions: [{ actor: "agent-runnable", command: "ouro doctor" }],
    }
  }))
  return results.filter((entry): entry is ReadinessIssueSummary => entry !== null)
}

/** File what a failed check found. A rejection (not just silence) needs a human; it stays degraded and visible while the retries go on. */
function report(agent: string, result: ConfigCheckResult, deps: VaultOutageDeps, firstReason = "vault unreachable"): void {
  const reason = result.error ?? firstReason
  if (result.backup) deps.onBackup(agent, reason, result.fix, result.backup)
  else if (result.providerFailure) deps.onProviderFailed(agent, reason, result.fix)
  else deps.onDegraded(agent, reason)
}

function keepChecking(agent: string, first: ConfigCheckResult, deps: VaultOutageDeps): void {
  const schedule = deps.schedule ?? ((run, delayMs) => setTimeout(run, delayMs))
  const maxDelayMs = deps.maxDelayMs ?? DEFAULT_MAX_DELAY_MS
  let delayMs = deps.initialDelayMs ?? DEFAULT_INITIAL_DELAY_MS

  const attempt = (): void => {
    void deps.check(agent).then((result) => {
      if (result.ok) {
        deps.onRecovered(agent)
        emitNervesEvent({
          component: "daemon",
          event: "daemon.vault_recovered",
          message: "the vault and the main providers answer again; agent left degraded mode",
          meta: { agent },
        })
        return
      }
      report(agent, result, deps, first.error)
      scheduleNext(result)
    }).catch((error: unknown) => {
      deps.onDegraded(agent, error instanceof Error ? error.message : String(error))
      scheduleNext(null)
    })
  }
  const scheduleNext = (last: ConfigCheckResult | null): void => {
    if (last?.backup) {
      schedule(attempt, BACKUP_RECHECK_MS)?.unref?.()
      return
    }
    schedule(attempt, delayMs)?.unref?.()
    delayMs = Math.min(delayMs * 2, maxDelayMs)
  }
  scheduleNext(first)
}
