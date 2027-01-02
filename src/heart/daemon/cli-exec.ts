/**
 * CLI command execution — the core runOuroCli function and its helpers.
 *
 * This is the junction box: it routes parsed commands to the appropriate
 * handler (local execution, daemon socket, or interactive flow).
 */

import { finalHandoffBlockers, HANDOFF_HEALTH_REFUSED_EXIT_CODE } from "./handoff-blockers"
import { isUtf8 } from "buffer"
import { execFileSync, execSync, spawn } from "child_process"
import { checkBlueBubblesHostTarget, currentOsAccount } from "../bluebubbles-host-account"
import { randomBytes, randomUUID } from "crypto"
import { writeFileAtomicSync } from "../atomic-file"
import type { EventEmitter } from "events"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
// semver's index loads the whole package; these load one function each.
import gt from "semver/functions/gt"
import valid from "semver/functions/valid"
const semver = { gt, valid }
import { defaultStableVaultEmail, getAgentBundlesRoot, hasStaleWorkbenchBundleEntry, getAgentRoot, getRepoRoot, resolveVaultConfig, getAgentDaemonLogsDir, setAgentName, type AgentConfig, type AgentProvider } from "../identity"
import { emitNervesEvent } from "../../nerves/runtime"
import type { ExternalId, FriendRecord, FriendStore, TrustLevel } from "@ouro.bot/friends"
import { dedupeFriends, mergeFriends } from "../../mind/friend-merge"
import { issueLinkCode } from "../../mind/friend-link-codes"
import type { DaemonCommand, DaemonResponse } from "./daemon"
import { getRuntimeMetadata } from "./runtime-metadata"
import { detectRuntimeMode } from "./runtime-mode"
import { detectPlatform } from "../platform"
import { ensureCurrentDaemonRuntime } from "./daemon-runtime-sync"
import { applyPendingUpdates, registerUpdateHook } from "../versioning/update-hooks"
import { bundleMetaHook } from "./hooks/bundle-meta"
import { agentConfigV2Hook } from "./hooks/agent-config-v2"
import { getChangelogPath, getPackageVersion } from "../../mind/bundle-manifest"
import { A2A_KEYS_PREFIX, parseA2AKeyFile, readVaultA2AKey, saveVaultA2AKey } from "../../a2a/vault-key"
import { getCredentialStore, probeCredentialVaultAccess, resetCredentialStore } from "../../repertoire/credential-access"
type VaultEscrowModule = typeof import("./vault-escrow-command")
// Loaded on use: the escrow pulls libsodium and the A2A client, which `ouro --version` and most commands never need.
const executeVaultEscrow: VaultEscrowModule["executeVaultEscrow"] = async (...args) => (await import("./vault-escrow-command")).executeVaultEscrow(...args)
const readUnlockSecretFromEscrow: VaultEscrowModule["readUnlockSecretFromEscrow"] = async (...args) => (await import("./vault-escrow-command")).readUnlockSecretFromEscrow(...args)
const resealEscrowAfterUnlockChange: VaultEscrowModule["resealEscrowAfterUnlockChange"] = async (...args) => (await import("./vault-escrow-command")).resealEscrowAfterUnlockChange(...args)
import { shareSecret } from "../../repertoire/shared-logins"
import type { RuntimeMcpServers } from "../../repertoire/mcp-manager"
import { createVaultAccount } from "../../repertoire/vault-setup"
import type { HatchCredentialsInput } from "../hatch/hatch-flow"
import { getVaultUnlockStatus, promptConfirmedVaultUnlockSecret, resolveVaultUnlockStore, storeVaultUnlockSecret, vaultUnlockSecretName, vaultUnlockReplaceRecoverFix, type VaultUnlockStoreKind } from "../../repertoire/vault-unlock"
import { parsePrivateRuntimeSession, formatThoughtTurns, getPrivateRuntimeSessionPath, followThoughts } from "./thoughts"
import { uninstallLaunchAgent, isDaemonInstalled, hostDaemonJobView, type LaunchdDeps } from "./launchd"
import {
  resolveHatchCredentials,
  readAgentConfigForAgent,
} from "../auth/auth-flow"
import { writeAgentConfigFile } from "../lane-keys"
import {
  parseVaultJson,
  providerCredentialMachineHomeDir,
  refreshProviderCredentialPool,
  splitProviderCredentialFields,
  summarizeProviderCredentialPool,
  upsertProviderCredential,
  type ProviderCredentialRecord,
} from "../provider-credentials"
import {
  mergeMachineRuntimeCredentialConfig,
  refreshMachineRuntimeCredentialConfig,
  refreshRuntimeCredentialConfig,
  upsertMachineRuntimeCredentialConfig,
  upsertRuntimeCredentialConfig,
  type RuntimeCredentialConfig,
  type RuntimeCredentialConfigReadResult,
} from "../runtime-credentials"
import { resolveEffectiveProviderBinding, type EffectiveProviderCredentialStatus } from "../provider-binding-resolver"
import {
  buildAgentProviderVisibility,
  readinessLabel,
} from "../provider-visibility"
import { refreshContextLossSentinel, type ContextLossSentinelGitStatus } from "../context-loss-sentinel"
import type { ProviderLane } from "../provider-lanes"
import { loadOrCreateMachineIdentity } from "../machine-identity"
import {
  collectCrossUserBlueBubblesHostAction,
  createDefaultBlueBubblesHostDeps,
  installBlueBubblesHostSharedHelper,
  requestCrossUserBlueBubblesHostAction,
  runBlueBubblesHostAction,
} from "./bluebubbles-host"
import { getDefaultModelForProvider, getProviderModelMismatchMessage } from "../provider-models"
import { getOuroCliHome, buildChangelogCommand, compareCliVersions } from "../versioning/ouro-version-manager"
import type { VersionIntent } from "../versioning/version-intent"
import { canInstallOuroV2, howToGetOuroV2, INSTALL_OURO_V2 } from "../versioning/install-ouro-v2"
import { SELF_UPDATE_FAILURE_OUTCOMES } from "../versioning/update-state"
import { isTarballNotServedYet, ReleaseInstallError } from "../versioning/release-sources"
import { CLI_UPDATE_CHECK_TIMEOUT_MS, type CheckForUpdateResult } from "../versioning/update-checker"
import { syncNow } from "../sync"
import type { SyncConfig } from "../config"
import { ensureMailboxRegistry, type MailroomRegistry } from "../../mailroom/core"
import { readMailroomRegistry, resolveHostedMailAuthority, resolveMailroomReader, type MailroomRuntimeConfig } from "../../mailroom/reader"
import { queuePendingMessage } from "../../mind/pending"
import {
  completeBackgroundOperation,
  failBackgroundOperation,
  markBackgroundOperationRunning,
  readBackgroundOperation,
  startBackgroundOperation,
  updateBackgroundOperation,
  type BackgroundOperationRecord,
} from "../background-operations"
import { listSessionActivity } from "../session-activity"
import { listTargetSessionCandidates } from "../target-resolution"
import type { HabitSessionSummary } from "../habits/habit-session-summary"
import { createSchedulerFireCommand } from "./scheduler-attestation"

import type {
  OuroCliCommand,
  OuroCliDeps,
  EnsureDaemonResult,
  GithubCopilotModel,
  SessionEntry,
  FriendCliCommand,
  AuthCliCommand,
  AuthVerifyCliCommand,
  ProviderCliCommand,
  RepairCliCommand,
  VaultCliCommand,
  DnsCliCommand,
  ChangelogCliCommand,
  RollbackCliCommand,
  VersionCliCommand,
  SelfUpdateCliCommand,
  AttentionCliCommand,
  PrivateDecisionsCliCommand,
  PrivateStatusCliCommand,
  WorkCardCliCommand,
  WorkSentinelCliCommand,
  NervesReviewCliCommand,
  McpServeCliCommand,
  AcpServeCliCommand,
  McpCanaryCliCommand,
  McpDoctorCliCommand,
  SetupCliCommand,
  HookCliCommand,
  HabitLocalCliCommand,
  DeskCliCommand,
  DeskAdminCliCommand,
  MigrateToDeskCliCommand,
  WhoamiCliCommand,
  VoiceCliCommand,
  SessionCliCommand,
  ThoughtsCliCommand,
  CloneCliCommand,
  SyncCliCommand,
  DoctorCliCommand,
  RsvpCliCommand,
  HelpCliCommand,
  RuntimeConfigScope,
  A2ACliCommand,
  GatewayServeCliCommand,
  A2AClientCliCommand,
} from "./cli-types"
import { parseOuroCommand, inferAgentNameFromRemote } from "./cli-parse"
import { withoutSignIn } from "./cli-arg-redaction"
import { isAgentProvider, usage } from "./cli-parse"
import { getGroupedHelp, getCommandHelp } from "./cli-help"
import { CLI_COMMANDS, cliHelpJson } from "./cli-manifest"
import { setAnsweringHandle } from "../letters/answering"
import { MailboxDoorError, renderMailboxResult, runMailboxAction } from "../letters/doors"

/** The codes the mailbox commands fail with: the doors' own checks and the daemon's letters writer. */
/** The codes `ouro mailbox handle set` refuses with, from src/heart/letters/answering.ts. */
export const HANDLE_SET_REFUSAL_CODES: ReadonlySet<string> = new Set(["bad-handle", "no-person", "which-person", "not-recipient", "answering-unreadable"])

export const MAILBOX_CLI_REFUSAL_CODES: ReadonlySet<string> = new Set([
  "daemon-down", "bad-input", "no-agent", "not-found",
  "invalid-letter", "no-person", "not-sender", "not-waiting", "no-answering-handle", "already-delivered", "chat-unavailable", "send-failed", "send-uncertain", "sent-unrecorded",
])
import {
  executePluginInstall,
  executePluginList,
  executePluginRemove,
} from "./plugin-cli"
import { deskServer, executeDeskCommand } from "./cli-desk"
import { executeDeskAdminCommand } from "./desk-admin"
import { formatNerveEntry, parseDuration, reviewNerveEvents } from "../../nerves/review/core"
import {
  parseStatusPayload,
  formatDaemonStatusOutput,
  formatVersionOutput,
  daemonUnavailableStatusOutput,
  isDaemonUnavailableError,
  isDaemonTimeoutError,
  formatMcpResponse,
  type StatusPayload,
} from "./cli-render"
import { readFirstBundleMetaVersion, createDefaultOuroCliDeps, defaultListDiscoveredAgents } from "./cli-defaults"
import { checkAgentConfig, checkAgentConfigWithProviderHealth, type LiveConfigCheckDeps } from "./agent-config-check"
import {
  formatPrivateDecisionReadJson,
  formatPrivateDecisionReadText,
  privateDecisionReadPayloadFromDaemonData,
} from "../private-runtime"
import { runDoctorChecks } from "./doctor"
import { formatDoctorOutput } from "./cli-render-doctor"
import { hasRunnableInteractiveRepair, runInteractiveRepair } from "./interactive-repair"
import type { DegradedAgent } from "./interactive-repair"
import { createAgenticDiagnosisProviderRuntime, runAgenticRepair, shouldFireRepairGuide } from "./agentic-repair"
import {
  genericReadinessIssue,
  isKnownReadinessIssue,
  renderReadinessIssueNextSteps,
  runGuidedReadinessRepair,
  type AgentReadinessIssue,
  type AgentReadinessReport,
  type RepairAction,
} from "./readiness-repair"
import {
  buildHumanReadinessSnapshot,
  type HumanReadinessItem,
} from "./human-readiness"
import {
  buildOuroHomeActions,
  renderAgentPickerScreen,
  renderHumanCommandBoard,
  renderHumanReadinessBoard,
  renderOuroHomeScreen,
  resolveNamedAgentSelection,
  resolveOuroHomeAction,
} from "./human-command-screens"
import { type TerminalSection } from "./terminal-ui"
import { pollDaemonStartup } from "./startup-tui"
import { PUBLIC_DAEMON_STARTUP_FAILURE_REASON } from "./daemon-bootstrap-startup"
import { pruneStaleEphemeralBundles } from "./stale-bundle-prune"
import { CommandProgress, UpProgress } from "./up-progress"
import { createProviderPingProgressReporter } from "./provider-ping-progress"
import { COPILOT_INTEGRATION_HEADERS } from "../providers/account-pool"
import type { PingResult, ProviderPingOptions } from "../provider-ping"
import { recordProviderLaneReadiness } from "../provider-readiness-cache"
import { listAllBundleAgents, listBundleSyncRows, listHomeBundleAgents, otherV1Machine } from "./agent-discovery"
import { machineDisplayName, moveAgentHomeHere } from "./agent-home"
import { handoffPresenceSense, joinPresenceRoster, presenceFailover, presenceStatusJson, renderPresenceStatus } from "./presence-roster"
import { readFailoverLeases, readLocalPresenceSettings, readPeerRecords, readPresence, readPresenceForAgent, writeLocalPresenceSettings } from "./presence"
import { listPrunableAgentBundles } from "./prunable-bundle"
import { runBootSyncProbe, type BootSyncProbeFinding, type BootSyncProbeStatus } from "./boot-sync-probe"
import { connectEntryNeedsAttention, renderConnectBay, summarizeProvidersForConnect, type ConnectMenuEntry } from "./connect-bay"
import {
  verifyEmbeddingsCapability,
  verifyPerplexityCapability,
} from "../runtime-capability-check"
import {
  normalizeVaultItemFieldName,
  PORKBUN_OPS_COMPATIBILITY_ALIAS,
  normalizePorkbunOpsAccount,
  porkbunOpsAccountFromItemName,
  requireVaultItemSecret,
  vaultItemTemplateSecretFields,
} from "./vault-items"
import { buildMcpBridgeRepairGuidance, buildMcpDoctorNextSteps, formatMcpStatusCanaryResult, formatMcpStatusDoctorResult, runMcpStatusCanary, SETUP_CANARY_TIMEOUT_MS, shellArg } from "./mcp-canary"
import { readJsonObject } from "./v2-bundle"
import { agentsOnV2OnlyMachine, anyAgentIn, captureV2Command, findLiveV2Daemon, findOuroV2Binary, hasNoModel, isV2Bundle, listChoosableAgents, ouroHere, runA2AProgram, runsOnOuroV2, runV2Command, startV2Chat, V2_PROVIDERS, v2AuthArgs } from "./v2-daemon"
import { activatePortableGit } from "./portable-git"
import { productTopLevelConfigKeys } from "../product/active"
import {
  blueBubblesListenerReadyAfterApply,
  formatBlueBubblesHostActionText,
  formatBlueBubblesWebhookConnectLine,
  reconcileBlueBubblesWebhookAfterConnect,
} from "./bluebubbles-cli-integration"

// Provider pings load the model SDKs, so they load when a command pings.
type ProviderPingModule = typeof import("../provider-ping")
// Loaded on use, so `ouro --version` stays under its module cap.
type V2LifecycleModule = typeof import("./v2-lifecycle")
const startV2Agents: V2LifecycleModule["startV2Agents"] = async (...args) => (await import("./v2-lifecycle")).startV2Agents(...args)
const stopV2Agents: V2LifecycleModule["stopV2Agents"] = async (...args) => (await import("./v2-lifecycle")).stopV2Agents(...args)
const v2AgentStatus: V2LifecycleModule["v2AgentStatus"] = async (...args) => (await import("./v2-lifecycle")).v2AgentStatus(...args)
const v2DoctorScope: V2LifecycleModule["v2DoctorScope"] = async (...args) => (await import("./v2-lifecycle")).v2DoctorScope(...args)
const v2MachineStatus: V2LifecycleModule["v2MachineStatus"] = async (...args) => (await import("./v2-lifecycle")).v2MachineStatus(...args)
const pingProvider: ProviderPingModule["pingProvider"] = async (...args) => (await import("../provider-ping")).pingProvider(...args)

// ── ensureDaemonRunning ──

const DEFAULT_DAEMON_STARTUP_TIMEOUT_MS = 60_000
const DEFAULT_DAEMON_STARTUP_POLL_INTERVAL_MS = 500
const DEFAULT_DAEMON_STARTUP_STABILITY_WINDOW_MS = 1_500
const DEFAULT_DAEMON_STARTUP_RETRY_LIMIT = 1
/**
 * Missed socket probes in a row, after the daemon first answered, before
 * startup calls it gone. One probe can time out (800 ms) while a new daemon
 * is busy starting its senses (2026-11-23 00:42:05Z: a healthy daemon was
 * reported as disappeared after a single slow probe).
 */
const DAEMON_STARTUP_DISAPPEARED_MISSES = 3

function setupReloadNotice(tool: "claude-code" | "codex"): string {
  const host = tool === "codex" ? "Codex" : "Claude Code"
  return `  reload required: open a fresh ${host} session so the host launches the newly registered MCP bridge; existing MCP processes keep their old runtime`
}

export async function runMcpServeCliLifecycle(
  server: { start: () => void; stop: () => void },
  input: Pick<EventEmitter, "once" | "removeListener">,
): Promise<void> {
  server.start()
  await new Promise<void>((resolve) => {
    let settled = false
    const finish = () => {
      if (settled) return
      settled = true
      input.removeListener("end", finish)
      input.removeListener("close", finish)
      server.stop()
      resolve()
    }
    input.once("end", finish)
    input.once("close", finish)
  })
}

function commandFailureText(error: unknown): string {
  const parts: string[] = []
  if (error instanceof Error) parts.push(error.message)
  else if (error !== undefined && error !== null) parts.push(String(error))
  const maybeOutput = error as { stdout?: unknown; stderr?: unknown; output?: unknown[] } | null
  if (maybeOutput?.stdout) parts.push(String(maybeOutput.stdout))
  if (maybeOutput?.stderr) parts.push(String(maybeOutput.stderr))
  if (Array.isArray(maybeOutput?.output)) {
    for (const chunk of maybeOutput.output) {
      if (chunk) parts.push(String(chunk))
    }
  }
  return parts.join("\n")
}

function isExistingMcpServerFailure(error: unknown): boolean {
  return /mcp server .+ already exists/i.test(commandFailureText(error))
    || /already exists in .+ config/i.test(commandFailureText(error))
}

/** The other name Claude Code already has a server for this agent under. Each name starts its own process in every session. */
function otherClaudeServerName(configPath: string, agent: string): string | undefined {
  let servers: Record<string, { args?: string[] }>
  try {
    servers = JSON.parse(fs.readFileSync(configPath, "utf-8")).mcpServers
  } catch {
    return undefined // no config yet, or one `claude mcp add` will report on itself
  }
  return Object.entries(servers ?? {}).find(([name, { args = [] }]) =>
    name !== `ouro-${agent}` && args.includes("mcp-serve")
    && (args[args.indexOf("--agent") + 1] === agent || path.basename(args[args.indexOf("--bundle") + 1] ?? "") === `${agent}.ouro`))?.[0]
}

function registerMcpServer(addCommand: string, removeCommand: string): "registered" | "replaced" {
  try {
    execSync(addCommand, { stdio: "pipe" })
    return "registered"
  } catch (error) {
    if (!isExistingMcpServerFailure(error)) throw error
    execSync(removeCommand, { stdio: "pipe" })
    execSync(addCommand, { stdio: "pipe" })
    return "replaced"
  }
}
const DEFAULT_DAEMON_STARTUP_LOG_LINES = 10
const RSVP_CLI_KINDS = new Set<RsvpCliCommand["kind"]>([
  "rsvp.doctor",
  "rsvp.incident",
  "rsvp.cutover",
  "rsvp.legacy-render",
  "rsvp.replay",
  "rsvp.config.import-legacy",
  "rsvp.habit.stage",
  "rsvp.import-legacy",
  "rsvp.refresh",
  "rsvp.compare",
  "rsvp.smoke",
])
const CONNECT_PROVIDER_ORIENTATION_PING_OPTIONS = {
  attemptPolicy: { maxAttempts: 1, baseDelayMs: 0, backoffMultiplier: 2 },
  timeoutMs: 5_000,
} satisfies Pick<ProviderPingOptions, "attemptPolicy" | "timeoutMs">

function isRsvpCliCommand(command: OuroCliCommand): command is RsvpCliCommand {
  return RSVP_CLI_KINDS.has(command.kind as RsvpCliCommand["kind"])
}

function summarizeCliUpdateCheckStatus(error: unknown, timedOut = false): string {
  const text = error instanceof Error ? error.message : String(error)
  const normalized = text.trim().toLowerCase()
  if (normalized.startsWith("could not install ")) {
    const firstLine = text.trim().split("\n")[0]
    const install = error instanceof Error && error.cause instanceof ReleaseInstallError ? error.cause : undefined
    const prefix = firstLine.replace(/:.*$/, "")
    if (install?.notServedYet ?? isTarballNotServedYet(text, prefix.slice("could not install ".length))) {
      return `skipped; ${prefix}: npm lists it but is not serving it yet, so the next run tries again`
    }
    const reason = install?.firstHardFailure ? `${prefix}: ${install.firstHardFailure}` : firstLine
    return `skipped; ${reason.slice(0, 160)}`
  }
  if (timedOut || normalized.includes("timed out") || normalized.includes("abort")) {
    return "skipped; registry did not answer"
  }
  if (normalized.includes("registry unavailable")) {
    return "skipped; registry unavailable"
  }
  if (
    normalized.includes("network") ||
    normalized.includes("fetch failed") ||
    normalized.includes("enotfound") ||
    normalized.includes("eai_again") ||
    normalized.includes("econnreset")
  ) {
    return "skipped; registry unavailable"
  }
  return "skipped; update check unavailable"
}

function returnCliFailure(deps: Pick<OuroCliDeps, "setExitCode" | "writeStdout">, message: string, exitCode = 1): string {
  deps.setExitCode?.(exitCode)
  deps.writeStdout(message)
  return message
}

function renderHabitSummaryCli(summary: HabitSessionSummary): string {
  return [
    `${summary.runId}  habit=${summary.habitName}  outcome=${summary.status}  completedAt=${summary.completedAt}`,
    summary.operationId ? `operation=${summary.operationId}` : null,
    `summary=${summary.summary}`,
    summary.nextLikelyStep ? `next=${summary.nextLikelyStep}` : null,
    summary.decisions.length > 0 ? `decisions=${summary.decisions.join("; ")}` : null,
    `pending=${summary.pending.count}${summary.pending.files.length > 0 ? ` (${summary.pending.files.join(", ")})` : ""}`,
    `messages=${summary.messagesSent.length}`,
    `tools=${summary.toolsUsed.length > 0 ? summary.toolsUsed.join(",") : "none"}`,
    summary.producedRefs.length > 0 ? `refs=${summary.producedRefs.map((ref) => `${ref.kind}:${ref.locator}`).join(",")}` : null,
    summary.errors.length > 0 ? `errors=${summary.errors.join("; ")}` : null,
    summary.warnings.length > 0 ? `warnings=${summary.warnings.join("; ")}` : null,
    `receipt=${summary.sources.receipt}`,
    `session=${summary.sources.session}`,
    `runtime=${summary.sources.runtimeState}`,
  ].filter((line): line is string => Boolean(line)).join("\n")
}

function executeNervesReviewCommand(command: NervesReviewCliCommand, deps: OuroCliDeps): string {
  let sinceMs: number | undefined
  if (command.since) {
    const parsed = parseDuration(command.since)
    if (parsed === null) {
      const message = `nerves-review: --since '${command.since}' is not a valid duration (e.g. 5m, 2h, 1d)`
      deps.setExitCode?.(2)
      deps.writeStdout(message)
      return message
    }
    sinceMs = parsed
  }

  const logsDir = getAgentDaemonLogsDir(command.agent)
  const filePath = path.join(logsDir, `${command.process}.ndjson`)
  const entries = reviewNerveEvents(filePath, {
    componentSubstring: command.component,
    eventSubstring: command.event,
    level: command.level,
    sinceMs,
    limit: command.limit,
    nowMs: Date.now(),
  })
  const message = entries.length === 0
    ? `(no matching nerves events in ${filePath})`
    : entries.map((entry) => command.json ? entry.raw : formatNerveEntry(entry)).join("\n")
  deps.writeStdout(message)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.nerves_review_cli_read",
    message: "nerves review CLI read local log events",
    meta: { agent: command.agent, process: command.process, count: entries.length, json: command.json },
  })
  return message
}

export function summarizeDaemonStartupFailure(result: EnsureDaemonResult): string {
  if (result.startupFailureReason && result.startupFailureReason.trim().length > 0) {
    return result.startupFailureReason
  }
  const firstLine = result.message.split(/\r?\n/, 1)[0]?.trim()
  return firstLine && firstLine.length > 0
    ? firstLine
    : "background service failed to finish booting"
}

function formatDaemonStartupProgressLine(
  serviceLabel: string,
  status: "waiting" | "answering" | "stabilizing",
  latestEvent?: string | null,
): string {
  const base = status === "waiting"
    ? `waiting for the ${serviceLabel} to answer`
    : status === "answering"
      ? `${serviceLabel} answered\n- waiting for this boot to publish its ready signal`
      : `${serviceLabel} answered\n- ready signal received; making sure it holds`
  const trimmedEvent = latestEvent?.trim()
  return trimmedEvent && status !== "stabilizing"
    ? `${base}\n- latest daemon event: ${trimmedEvent}`
    : base
}

export async function runCliUpdateCheckWithTimeout(
  checkForCliUpdate: NonNullable<OuroCliDeps["checkForCliUpdate"]>,
  timeoutMs = CLI_UPDATE_CHECK_TIMEOUT_MS,
): Promise<{ result: CheckForUpdateResult; timedOut: boolean }> {
  return await new Promise((resolve, reject) => {
    let settled = false
    const timeoutId = setTimeout(() => {
      settled = true
      resolve({
        timedOut: true,
        result: {
          available: false,
          error: `update check timed out after ${Math.max(1, Math.round(timeoutMs / 1000))}s`,
        },
      })
    }, timeoutMs)

    /* v8 ignore start -- Promise-settlement wiring is exercised by command tests; v8 misses these callback lines @preserve */
    void checkForCliUpdate()
      .then((result) => {
        if (settled) return
        settled = true
        clearTimeout(timeoutId)
        resolve({ result, timedOut: false })
      })
      .catch((error) => {
        if (settled) return
        settled = true
        clearTimeout(timeoutId)
        reject(error)
      })
    /* v8 ignore stop */
  })
}

async function checkAgentProviders(
  deps: OuroCliDeps,
  agents: string[],
  onProgress?: (message: string) => void,
): Promise<DegradedAgent[]> {
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  const degraded: DegradedAgent[] = []

  for (const agent of [...new Set(agents)]) {
    try {
      const result = await checkAgentProviderHealth(agent, bundlesRoot, deps, onProgress)
      if (result.ok) continue
      const errorReason = result.error ?? "agent provider health check failed"
      const fixHint = result.fix ?? ""
      degraded.push({ agent, errorReason, fixHint, ...(result.issue ? { issue: result.issue } : {}) })
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.agent_config_invalid",
        message: errorReason,
        meta: { agent, fixProvided: fixHint.length > 0, source: "already-running-provider-check" },
      })
    } catch (error) {
      const errorReason = error instanceof Error ? error.message : String(error)
      degraded.push({
        agent,
        errorReason,
        fixHint: "Run 'ouro doctor' for diagnostics, then retry 'ouro up'.",
      })
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.agent_config_invalid",
        message: errorReason,
        meta: { agent, fixProvided: true, source: "already-running-provider-check" },
      })
    }
  }

  return degraded
}

type StatusProviderRow = StatusPayload["providers"][number]

interface DaemonStatusProviderCheckResult {
  degraded: DegradedAgent[]
  needsLiveReadinessRefresh: boolean
}

function degradedFromStatusProviderRow(row: StatusProviderRow): DegradedAgent {
  const binding = row.provider === "unconfigured" ? row.provider : `${row.provider} / ${row.model}`
  const detail = row.detail ? `: ${row.detail}` : ""
  const fixHint = row.detail && row.detail.startsWith("ouro ")
    ? `Run \`${row.detail}\`.`
    : "Run `ouro status` or `ouro doctor` for provider details."
  return {
    agent: row.agent,
    errorReason: `${row.lane} provider ${binding} readiness is ${row.readiness}${detail}`,
    fixHint,
  }
}

function providerStatusRowsCoverAgents(rows: StatusProviderRow[], agents: string[]): boolean {
  for (const agent of agents) {
    const lanes = new Set(rows.filter((row) => row.agent === agent).map((row) => row.lane))
    if (!lanes.has("outward") || !lanes.has("inner")) return false
  }
  return true
}

function providerRowNeedsLiveReadinessRefresh(row: StatusProviderRow): boolean {
  return row.provider !== "unconfigured" && row.readiness === "unknown"
}

async function checkAgentProvidersFromDaemonStatus(
  deps: OuroCliDeps,
  agents: string[],
  onProgress?: (message: string) => void,
): Promise<DaemonStatusProviderCheckResult | null> {
  const uniqueAgents = [...new Set(agents)]
  if (uniqueAgents.length === 0) return { degraded: [], needsLiveReadinessRefresh: false }
  let response
  try {
    response = await deps.sendCommand(deps.socketPath, { kind: "daemon.status" })
  } catch {
    // Fall through to the same foreground-check fallback used for empty status responses.
  }
  if (!response || !response.ok) return null
  const payload = parseStatusPayload(response.data)
  if (!payload) return null
  const rows = payload.providers.filter((row) => uniqueAgents.includes(row.agent))
  if (!providerStatusRowsCoverAgents(rows, uniqueAgents)) return null

  const degraded: DegradedAgent[] = []
  const degradedAgents = new Set<string>()
  for (const row of rows) {
    if (row.readiness === "ready" || degradedAgents.has(row.agent)) continue
    degraded.push(degradedFromStatusProviderRow(row))
    degradedAgents.add(row.agent)
  }
  onProgress?.(degraded.length === 0
    ? "provider readiness confirmed by daemon status"
    : "provider readiness reported by daemon status")
  return {
    degraded,
    needsLiveReadinessRefresh: rows.some(providerRowNeedsLiveReadinessRefresh),
  }
}

async function checkAgentProviderHealth(
  agentName: string,
  bundlesRoot: string,
  deps: OuroCliDeps,
  onProgress?: (message: string) => void,
  options: Pick<LiveConfigCheckDeps, "providerPingOptions" | "recordReadiness" | "tryBackups"> = {},
): ReturnType<typeof checkAgentConfigWithProviderHealth> {
  const liveDeps: LiveConfigCheckDeps = {}
  if (deps.homeDir) liveDeps.homeDir = deps.homeDir
  if (onProgress) liveDeps.onProgress = onProgress
  if (options.providerPingOptions) liveDeps.providerPingOptions = options.providerPingOptions
  if (options.recordReadiness !== undefined) liveDeps.recordReadiness = options.recordReadiness
  if (options.tryBackups) liveDeps.tryBackups = true
  if (
    liveDeps.homeDir ||
    liveDeps.onProgress ||
    liveDeps.providerPingOptions ||
    liveDeps.recordReadiness !== undefined ||
    liveDeps.tryBackups
  ) {
    return checkAgentConfigWithProviderHealth(agentName, bundlesRoot, liveDeps)
  }
  return checkAgentConfigWithProviderHealth(agentName, bundlesRoot)
}

async function listCliAgents(deps: OuroCliDeps): Promise<string[]> {
  if (deps.listDiscoveredAgents) {
    return Promise.resolve(deps.listDiscoveredAgents())
  }
  if (deps.bundlesRoot) {
    return listChoosableAgents({ bundlesRoot: deps.bundlesRoot })
  }
  return []
}

/** Whether to ask which agent to use. A script gets the names and exit 1 instead: its stdin may never answer. */
export function canAskPerson(deps: OuroCliDeps): boolean {
  return deps.canAskPerson?.() ?? true
}

type AgentResolutionFailureMode = "throw" | "return-message"
type MissingAgentResolvableKind =
  | "daemon.logs.prune"
  | "mailbox.action"
  | "friend.list"
  | "friend.show"
  | "friend.create"
  | "friend.update"
  | "friend.linkCode"
  | "friend.merge"
  | "friend.dedupe"
  | "habit.list"
  | "habit.create"
  | "habit.runs"
  | "habit.inspect"
  | "provider.use"
  | "provider.check"
  | "provider.status"
  | "provider.refresh"
  | "vault.create"
  | "vault.replace"
  | "vault.recover"
  | "vault.unlock"
  | "vault.escrow"
  | "vault.status"
  | "vault.config.set"
  | "vault.config.status"
  | "vault.copies-key"
  | "vault.share"
  | "vault.shared-login"
  | "vault.provider-credential"
  | "vault.a2a-key"
  | "vault.item.set"
  | "vault.item.status"
  | "vault.item.list"
  | "dns.workflow"
  | "connect"
  | "account.ensure"
  | "mail.backfill-indexes"
  | "mail.sync-cache"
  | "mail.sweep-orphans"
  | "auth.run"
  | "auth.verify"
  | "setup"
  | "bluebubbles.replay"
  | "bluebubbles.context-smoke"
  | "thoughts"
  | "attention.list"
  | "attention.show"
  | "attention.history"
  | "private.decisions"
  | "private.status"
  | "session.list"
  | "a2a.card"
  | "a2a.onboard"
  | "a2a.serve"
  | "a2a.escalation"
  | "a2a.delegatedCommands"
  | "a2a.relay"
  | "voice.join"
  | "voice.leave"
  | "voice.status"
  | "presence.join"
  | "presence.handoff"
  | "presence.status"
  | "presence.failover"
  | "mcp.canary"
  | "mcp.doctor"
  | "mcp-serve"
  | "acp-serve"
  | "external.event.submit"
  | "sync"

type ResolvedAgentCommand<T extends { agent?: string }> = Omit<T, "agent"> & { agent: string }
type MissingAgentResolvableCommand = Extract<OuroCliCommand, { kind: MissingAgentResolvableKind }>
type ResolvedOuroCliCommand =
  | Exclude<OuroCliCommand, MissingAgentResolvableCommand>
  | {
    [K in MissingAgentResolvableKind]: ResolvedAgentCommand<Extract<OuroCliCommand, { kind: K }>>
  }[MissingAgentResolvableKind]

/** Why no agent could be picked, as the commands' Ouro AX cards name it. */
type AgentResolutionFailure = "no-agent" | "which-agent"

type AgentResolutionOutcome =
  | { ok: true; command: ResolvedOuroCliCommand }
  | { ok: false; code: AgentResolutionFailure; message: string; failureMode: AgentResolutionFailureMode }

type AgentNameResolutionOutcome =
  | { ok: true; agent: string }
  | { ok: false; code: AgentResolutionFailure; message: string; failureMode: AgentResolutionFailureMode }

function runtimeContextAgentName(deps: OuroCliDeps): string | undefined {
  try {
    return deps.whoamiInfo?.().agentName.trim() || undefined
  } catch {
    return undefined
  }
}

function normalizeCliAgentNames(agentNames: string[]): string[] {
  return [...new Set(agentNames.map((agent) => agent.trim()).filter((agent) => agent.length > 0))]
}

function resolveSelectedCliAgent(answer: string, agentNames: string[]): string | undefined {
  const trimmed = answer.trim()
  if (!trimmed) return undefined
  const byName = agentNames.find((agent) => agent.toLowerCase() === trimmed.toLowerCase())
  if (byName) return byName
  const parsedIndex = Number.parseInt(trimmed, 10)
  if (Number.isNaN(parsedIndex)) return undefined
  return agentNames[parsedIndex - 1]
}

const addAgentHint = "Run `ouro` to hatch one or `ouro clone <remote>` to add an existing agent."

function noAgentsFoundMessage(): string {
  return `no agents found. ${addAgentHint}`
}

function multipleAgentsFoundMessage(agentNames: string[]): string {
  return [
    `multiple agents found: ${agentNames.join(", ")}`,
    "Re-run with --agent <name>.",
  ].join("\n")
}

function invalidAgentSelectionMessage(agentNames: string[]): string {
  return [
    `invalid agent selection. Available agents: ${agentNames.join(", ")}`,
    "Re-run with --agent <name>.",
  ].join("\n")
}

function agentResolutionFailureMode(command: OuroCliCommand): AgentResolutionFailureMode | undefined {
  switch (command.kind) {
    case "daemon.logs.prune":
    case "friend.list":
    case "friend.show":
    case "friend.create":
    case "friend.update":
    case "friend.linkCode":
    case "friend.merge":
    case "friend.dedupe":
    case "habit.list":
    case "habit.create":
    case "habit.runs":
    case "habit.inspect":
    case "habit.summary":
    case "nerves-review":
    case "thoughts":
    case "attention.list":
    case "attention.show":
    case "attention.history":
    case "private.decisions":
    case "private.status":
    case "work.card":
    case "work.sentinel":
    case "work.sentinel.refresh":
    case "session.list":
      return "return-message"
    case "a2a.card":
    case "a2a.onboard":
    case "a2a.serve":
    case "a2a.escalation":
    case "a2a.delegatedCommands":
    case "a2a.relay":
    case "mailbox.action":
    case "mailbox.handle.set":
      return "throw"
    case "provider.use":
    case "provider.check":
    case "provider.status":
    case "provider.refresh":
    case "vault.create":
    case "vault.replace":
    case "vault.recover":
    case "vault.unlock":
    case "vault.escrow":
    case "vault.status":
    case "vault.config.set":
    case "vault.config.status":
    case "vault.copies-key":
    case "vault.share":
    case "vault.shared-login":
    case "vault.provider-credential":
    case "vault.a2a-key":
    case "vault.item.set":
    case "vault.item.status":
    case "vault.item.list":
    case "dns.workflow":
    case "connect":
    case "account.ensure":
    case "mail.sync-cache":
    case "mail.sweep-orphans":
    case "auth.run":
    case "auth.verify":
    case "setup":
    case "bluebubbles.replay":
    case "bluebubbles.context-smoke":
    case "voice.join":
    case "voice.leave":
    case "voice.status":
    case "presence.join":
    case "presence.handoff":
    case "presence.status":
    case "presence.failover":
    case "mcp.canary":
    case "mcp.doctor":
    case "mcp-serve":
    case "acp-serve":
    case "external.event.submit":
    case "sync":
      return "throw"
    default:
      return undefined
  }
}

async function resolveMissingAgentName(
  deps: OuroCliDeps,
  failureMode: AgentResolutionFailureMode,
  candidateOverride?: string[],
): Promise<AgentNameResolutionOutcome> {
  const runtimeAgent = runtimeContextAgentName(deps)
  if (runtimeAgent) {
    return { ok: true, agent: runtimeAgent }
  }

  const discoveredAgents = normalizeCliAgentNames(candidateOverride ?? await listCliAgents(deps))
  if (discoveredAgents.length === 0) {
    return { ok: false, code: "no-agent", message: noAgentsFoundMessage(), failureMode }
  }
  if (discoveredAgents.length === 1) {
    return { ok: true, agent: discoveredAgents[0] }
  }
  if (!deps.promptInput || !canAskPerson(deps)) {
    return { ok: false, code: "which-agent", message: multipleAgentsFoundMessage(discoveredAgents), failureMode }
  }

  const answer = await deps.promptInput([
    "Which agent should this use?",
    ...discoveredAgents.map((agent, index) => `${index + 1}. ${agent}`),
    `Choose [1-${discoveredAgents.length}] or type a name: `,
  ].join("\n"))
  const selectedAgent = resolveSelectedCliAgent(answer, discoveredAgents)
  if (!selectedAgent) {
    return { ok: false, code: "which-agent", message: invalidAgentSelectionMessage(discoveredAgents), failureMode }
  }
  return { ok: true, agent: selectedAgent }
}

async function resolveCommandAgent(
  command: OuroCliCommand,
  deps: OuroCliDeps,
): Promise<AgentResolutionOutcome> {
  const failureMode = agentResolutionFailureMode(command)
  if (!failureMode) {
    return { ok: true, command: command as ResolvedOuroCliCommand }
  }

  const explicitAgent = "agent" in command && typeof command.agent === "string" ? command.agent.trim() : ""
  if (explicitAgent) {
    return { ok: true, command: { ...command, agent: explicitAgent } as ResolvedOuroCliCommand }
  }

  const resolvedAgent = await resolveMissingAgentName(
    // Standard input carries the protocol for the two servers and the secret for --secret-stdin, so a question would eat it.
    command.kind === "mcp-serve" || command.kind === "acp-serve" || (command.kind === "vault.item.set" && command.secretStdin)
      ? { ...deps, promptInput: undefined }
      : deps,
    failureMode,
    command.kind === "daemon.logs.prune"
      ? listPrunableAgentBundles({ bundlesRoot: deps.bundlesRoot ?? getAgentBundlesRoot() })
      : undefined,
  )
  if (!resolvedAgent.ok) return resolvedAgent
  return { ok: true, command: { ...command, agent: resolvedAgent.agent } as ResolvedOuroCliCommand }
}

function managedAgentsSignature(agentNames: string[]): string {
  const unique = [...new Set(agentNames.map((agent) => agent.trim()).filter((agent) => agent.length > 0))].sort()
  return unique.length > 0 ? unique.join(",") : "(none)"
}

type StartupProviderCheckResult = {
  degraded: DegradedAgent[]
  source: "daemon-status" | "live-provider-check" | "offline-config"
}

async function checkAlreadyRunningAgentProviders(deps: OuroCliDeps, onProgress?: (message: string) => void): Promise<StartupProviderCheckResult> {
  // Check only the agents this machine runs; an agent homed elsewhere is not ours to repair here.
  const agents = deps.listHomeAgents ? await Promise.resolve(deps.listHomeAgents()) : await listCliAgents(deps)
  const statusResult = await checkAgentProvidersFromDaemonStatus(deps, agents, onProgress)
  if (statusResult) {
    const configResult = await checkAgentConfigsOffline(deps, agents)
    if (configResult.length > 0) {
      return { degraded: [...statusResult.degraded, ...configResult], source: "daemon-status" }
    }
    if (statusResult.needsLiveReadinessRefresh) {
      return { degraded: await checkAgentProviders(deps, agents, onProgress), source: "live-provider-check" }
    }
    return { degraded: statusResult.degraded, source: "daemon-status" }
  }
  return { degraded: await checkAgentConfigsOffline(deps, agents, onProgress), source: "offline-config" }
}

async function checkAgentConfigsOffline(
  deps: OuroCliDeps,
  agents: string[],
  onProgress?: (message: string) => void,
): Promise<DegradedAgent[]> {
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  const degraded: DegradedAgent[] = []

  for (const agent of [...new Set(agents)]) {
    try {
      const result = checkAgentConfig(agent, bundlesRoot)
      if (result.ok) continue
      const errorReason = result.error ?? "agent config validation failed"
      const fixHint = result.fix ?? ""
      degraded.push({ agent, errorReason, fixHint, ...(result.issue ? { issue: result.issue } : {}) })
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.agent_config_invalid",
        message: errorReason,
        meta: { agent, fixProvided: fixHint.length > 0, source: "already-running-offline-config-check" },
      })
    } catch (error) {
      const errorReason = error instanceof Error ? error.message : String(error)
      degraded.push({
        agent,
        errorReason,
        fixHint: "Run 'ouro doctor' for diagnostics, then retry 'ouro up'.",
      })
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.agent_config_invalid",
        message: errorReason,
        meta: { agent, fixProvided: true, source: "already-running-offline-config-check" },
      })
    }
  }

  onProgress?.(degraded.length === 0
    ? "agent config validated offline; provider readiness will refresh on explicit provider commands"
    : "agent config validation reported by offline startup check")
  return degraded
}

function readinessIssueFromDegraded(entry: DegradedAgent): AgentReadinessIssue {
  return entry.issue ?? genericReadinessIssue({
    summary: `${entry.agent}: ${entry.errorReason}`,
    ...(entry.fixHint ? { fix: entry.fixHint } : {}),
  })
}

function writeProviderRepairSummary(
  deps: Pick<OuroCliDeps, "writeStdout">,
  title: string,
  degraded: DegradedAgent[],
): void {
  const blocks = degraded.map((entry) => renderReadinessIssueNextSteps(readinessIssueFromDegraded(entry)).join("\n"))
  deps.writeStdout([title, ...blocks].join("\n\n"))
}

function formatDaemonStatusJsonOutput(response: DaemonResponse): string {
  return JSON.stringify(response.data ?? {
    ok: response.ok,
    ...(response.summary ? { summary: response.summary } : {}),
    ...(response.message ? { message: response.message } : {}),
    ...(response.error ? { error: response.error } : {}),
  }, null, 2)
}

/**
 * The command needs v1's running daemon and it isn't up: a failure (exit 1) with the `daemon-down` code its card names.
 * A line that names no agent goes to v1's daemon where an agent is on v1, so it says how to reach one on ouro-v2.
 */
function daemonDown(command: OuroCliCommand, deps: OuroCliDeps): never {
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  const onV2 = "agent" in command && command.agent ? [] : listChoosableAgents({ bundlesRoot }).filter((agent) => runsOnV2(agent, deps))
  const other = onV2.length > 0 ? `, or name an agent on ouro-v2, which needs no v1 daemon: --agent ${shellArg(onV2[0]!)}` : ""
  const message = `daemon unavailable — start with \`ouro up\` first${other}`
  emitNervesEvent({
    level: "warn",
    component: "daemon",
    event: "daemon.cli_daemon_down",
    message: "a CLI command needed the daemon and it was not running",
    meta: { command: command.kind, code: "daemon-down" },
  })
  throw Object.assign(new Error(message), { code: "daemon-down" })
}

const askInstead = (agent: string): string => `msg --to ${agent} "<message>" --why "<who asked you, and what they said>"`

/**
 * Refuses the commands that use only what v1 keeps. For an ouro-v2 agent the reads would find nothing and say so, which
 * looks like "no conversations" or "nothing promised", and a poke would wait in a v1 queue nobody reads.
 */
function refuseV1Only(command: ResolvedOuroCliCommand, deps: OuroCliDeps): void {
  const has = command.kind === "mailbox.action" ? LETTERS[command.action] : V1_ONLY[command.kind]
  if (!has || !("agent" in command) || typeof command.agent !== "string" || !runsOnV2(command.agent, deps)) return
  const agent = shellArg(command.agent)
  const item = command.kind === "attention.show" ? ` ${shellArg(command.id)}` : ""
  const next = has.run ? `${has.run}${item} --agent ${agent}` : askInstead(agent)
  throw Object.assign(new Error(`${command.agent} runs on ouro-v2, ${has.why} Run: ouro ${next}`), { code: "runs-on-v2" })
}

const PROMISES = { why: "which keeps the promises an agent made instead of an attention queue.", run: "obligations" }
const NO_PRIVATE_RUNTIME = { why: "which has no private runtime. Its conversations show what it has been doing.", run: "sessions" }
const NO_WORK_RECORDS = { why: "which keeps no work card or sentinel. Its open promises show what it still has to do.", run: "obligations" }

const NO_ROSTER = { why: "whose copies on several machines need no roster, home or handoff. Doctor lists the copies and how each is.", run: "doctor" }
const NO_LOCAL_AUDIO = { why: "whose voice is phone calls, so it can't join a call through this Mac's audio. Ask it instead." }
const NO_SHEPHERD = { why: "which keeps no Shepherd composer, mandates or pauses here. Ask it about the coding sessions instead." }

const HABIT_RUNS = { why: "whose habit runs this command can't read. Ask it instead." }
const WAKES = { why: "which runs its own habits and can't be woken from here. Ask it instead." }

const NO_GRANTS = { why: "which keeps no such grants. What another agent can get it to do follows from how far it trusts that friend.", run: "friend list" }

const NO_LETTERS = { why: "which files no letters: its person answers it in a chat. Ask it where the question stands." }
/** ouro-v2 asks its person in a chat and keeps no letters, so each letter command names what does its job there. */
const LETTERS: Record<import("../letters/doors").MailboxActionId, { why: string; run?: string }> = {
  mailbox_send: { why: "which asks its person in a chat instead of a letter. Give it the question to pass on." },
  mailbox_list: { why: "which files no letters: it asks its person in a chat. Approvals are what waits for them here.", run: "approvals" },
  mailbox_read: NO_LETTERS,
  mailbox_wait: NO_LETTERS,
  mailbox_withdraw: NO_LETTERS,
  mailbox_deliver: NO_LETTERS,
}

/** Why each command is no use for an ouro-v2 agent, and the command to run instead; without one, a message to the agent. */
const V1_ONLY: Partial<Record<OuroCliCommand["kind"], { why: string; run?: string }>> = {
  "attention.list": PROMISES,
  "attention.show": { ...PROMISES, run: "obligations --show" },
  "attention.history": { ...PROMISES, run: "obligations --status all" },
  "thoughts": NO_PRIVATE_RUNTIME,
  "private.status": NO_PRIVATE_RUNTIME,
  "private.decisions": NO_PRIVATE_RUNTIME,
  "work.card": NO_WORK_RECORDS,
  "work.sentinel": NO_WORK_RECORDS,
  "work.sentinel.refresh": NO_WORK_RECORDS,
  "habit.runs": HABIT_RUNS,
  "habit.inspect": HABIT_RUNS,
  "habit.summary": HABIT_RUNS,
  "habit.cancel": HABIT_RUNS,
  "habit.probe": WAKES,
  "habit.poke": WAKES,
  "task.poke": WAKES,
  "await.poke": WAKES,
  "presence.join": NO_ROSTER,
  "presence.handoff": NO_ROSTER,
  "presence.status": NO_ROSTER,
  "presence.failover": NO_ROSTER,
  "agent.move": NO_ROSTER,
  "mailbox.handle.set": { why: "which takes a person's answer in any chat linked to their friend record. Find the record, then add the handle with ouro friend link.", run: "friend list" },
  "friend.linkCode": { why: "which takes no link codes. Link the account itself: ouro friend link with the friend's id, a --provider and the --external-id they have there.", run: "friend list" },
  "voice.join": NO_LOCAL_AUDIO,
  "voice.leave": NO_LOCAL_AUDIO,
  "voice.status": { why: "whose voice is phone calls. This checks its number and keys.", run: "connect voice" },
  "a2a.serve": { why: "which serves other agents itself once that is set up.", run: "connect a2a" },
  "a2a.escalation": NO_GRANTS,
  "a2a.delegatedCommands": NO_GRANTS,
  "shepherd.chat": NO_SHEPHERD,
  "shepherd.status": NO_SHEPHERD,
  "shepherd.inspect": NO_SHEPHERD,
  "shepherd.pause": NO_SHEPHERD,
  "shepherd.resume": NO_SHEPHERD,
  "shepherd.mandate.grant": NO_SHEPHERD,
  "shepherd.mandate.revoke": NO_SHEPHERD,
  "shepherd.reconcile": NO_SHEPHERD,
  "shepherd.maintenance": NO_SHEPHERD,
}

/** What `ouro-v2 friend` is asked for an agent on ouro-v2; null for what only this program does yet. */
function friendLineForV2(command: FriendCliCommand): string[] | null {
  const identity = (command: { friendId: string; provider: string; externalId: string }) => ["--friend", command.friendId, "--provider", command.provider, "--external-id", command.externalId]
  switch (command.kind) {
    case "friend.list": return ["friend", "list"]
    case "friend.show": return ["friend", "show", command.friendId]
    case "friend.create": return ["friend", "create", "--name", command.name, ...(command.trustLevel ? ["--trust", command.trustLevel] : [])]
    case "friend.update": return ["friend", "update", command.friendId,
      ...(command.trustLevel ? ["--trust", command.trustLevel] : []),
      ...(command.admissionState ? ["--admission", command.admissionState] : []),
      ...(command.initiativePolicy ? ["--initiative", command.initiativePolicy] : []),
      ...(command.capabilityProfileId ? ["--profile", command.capabilityProfileId] : [])]
    case "friend.link": return ["friend", "link", ...identity(command)]
    case "friend.unlink": return ["friend", "unlink", ...identity(command)]
    default: return null
  }
}

/** Hands an event to an ouro-v2 agent. There an event wakes the agent only when a watch it set matches, so the answer says so. */
async function submitEventOnV2(command: Extract<ResolvedOuroCliCommand, { kind: "external.event.submit" }>, deps: OuroCliDeps): Promise<string> {
  const { agent } = command
  if (command.wake === false) {
    throw Object.assign(new Error(`${agent} runs on ouro-v2, where its own watches decide which events wake it, so --no-wake can't be promised. Nothing was submitted. Run this again without --no-wake.`), { code: "v1-only-flag" })
  }
  const { addV2Event } = await import("../external-events/v2-events-log")
  const { line, added } = addV2Event(agentBundleRoot(agent, deps), command)
  const text = added
    ? `Added to ${agent}'s events: ${line}\nIt wakes ${agent} if a watch ${agent} set matches it. To be sure ${agent} hears of it, run: ouro ${askInstead(shellArg(agent))}`
    : `${agent} already has this event, so nothing was added: ${line}`
  deps.writeStdout(text)
  return text
}

/** Sends an `ouro msg` to an ouro-v2 agent and prints its reply; null when the agent's messages go through the v1 daemon. */
async function messageV2Agent(command: Extract<OuroCliCommand, { kind: "message.send" }>, deps: OuroCliDeps): Promise<string | null> {
  const { sendToV2Agent } = await import("./v2-message")
  const sent = await sendToV2Agent(command, deps)
  if (!sent) return null
  if (sent.failed) throw Object.assign(new Error(sent.text), { code: "turn-failed" })
  deps.writeStdout(sent.text)
  return sent.text
}

/** Installs ouro-v2 when this computer has none and can. False when it can't, and the caller says what that means. */
export async function getOuroV2(effect: string, deps: OuroCliDeps, say: (line: string) => void = deps.writeStdout): Promise<boolean> {
  if (!deps.installOuroV2) return false
  say("Installing what runs agents here (ouro-v2). This can take a minute.")
  try {
    await deps.installOuroV2()
  } catch (error) {
    // Node's "fetch failed" keeps what went wrong, such as a refused connection, in its cause.
    const { message, cause } = error as Error & { cause?: { message?: string } }
    throw Object.assign(new Error(`ouro-v2, which runs agents here, couldn't be installed, so ${effect}: ${message}${cause?.message ? ` (${cause.message})` : ""}.\nTry again, or install it yourself: ${INSTALL_OURO_V2}`), { code: "v2-missing" })
  }
  return true
}

/** The error for a command that needs ouro-v2 where it isn't installed. `ouro update` installs it only for an agent here. It is here because the Ouro AX census looks for a card's codes in this file. */
export function v2Missing(why: string, effect: string, updateInstalls = canInstallOuroV2()): Error {
  const message = [
    `${why}, and ouro-v2 isn't on this terminal's PATH or in ~/.local/bin, so ${effect}.`,
    howToGetOuroV2(updateInstalls),
    "If it is installed somewhere else, add its folder to PATH instead.",
  ].join("\n")
  return Object.assign(new Error(message), { code: "v2-missing" })
}

export function agentBundleRoot(agent: string, deps: OuroCliDeps): string {
  return path.join(deps.bundlesRoot ?? getAgentBundlesRoot(), `${agent}.ouro`)
}

function runsOnV2(agent: string, deps: OuroCliDeps): boolean {
  return runsOnOuroV2(agentBundleRoot(agent, deps))
}

/**
 * Opens an ouro-v2 agent's chat with ouro-v2 and returns true; returns false for a v1 agent. Every chat entry asks this
 * before it starts the v1 daemon, which can't read a v2 agent.json and can take over ouro-v2's launchd job.
 */
async function openV2Chat(agent: string, deps: OuroCliDeps): Promise<boolean> {
  if (!runsOnV2(agent, deps)) return false
  const bundleRoot = agentBundleRoot(agent, deps)
  const exitCode = await (deps.startV2Chat ?? startV2Chat)(agent, bundleRoot)
  if (exitCode === null) {
    throw v2Missing(`${agent} runs on ouro-v2`, "the chat can't open")
  }
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return true
}

/** Serves an ouro-v2 agent to a coding tool with ouro-v2; its stdin and stdout are the tool's. */
async function serveFromV2(command: Extract<ResolvedOuroCliCommand, { kind: "mcp-serve" | "acp-serve" }>, deps: OuroCliDeps): Promise<string> {
  const { kind, agent } = command
  const bundleRoot = agentBundleRoot(agent, deps)
  // Dropping one of these quietly would change who the tool speaks as, or which tools the session gets.
  const v1Flag = command.workbenchMcp !== undefined ? "--workbench-mcp"
    : command.kind === "mcp-serve" ? undefined
      : command.observeOnly ? "--observe-only" : command.friendId ? "--friend-id" : undefined
  if (v1Flag) {
    throw Object.assign(new Error(`${v1Flag} works only for agents on v1, and ${agent} runs on ouro-v2. Without it, run: ouro ${kind} --agent ${shellArg(agent)}`), { code: "v1-only-flag" })
  }
  const extra = command.kind === "mcp-serve"
    ? command.friendId ? ["--friend", command.friendId] : []
    : [...(command.trust ? ["--trust", command.trust] : []), ...(command.lane ? ["--lane", command.lane] : [])]
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = await (deps.runV2Command ?? runV2Command)(kind, [kind, "--bundle", bundleRoot, ...extra])
  if (exitCode === null) throw v2Missing(`${agent} runs on ouro-v2`, "it can't be served")
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return ""
}

/** Runs an ouro-v2 command on an agent that runs there, and leaves the output and exit code to ouro-v2. */
export async function runOnV2(agent: string, name: string, args: string[], withoutIt: string, deps: OuroCliDeps, input?: string): Promise<string> {
  const line = [...name.split(" "), ...args, "--bundle", agentBundleRoot(agent, deps)]
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = await (deps.runV2Command ?? runV2Command)(name, line, ...(input === undefined ? [] : [{ input }]))
  if (exitCode === null) throw v2Missing(`${agent} runs on ouro-v2`, withoutIt)
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return ""
}

const noSuchAgent = (named: string, here: string[]): Error =>
  Object.assign(new Error(`There is no agent named ${named} here. ${here.length ? `Agents here: ${here.join(", ")}.` : addAgentHint}`), { code: "no-agent" })

function hasAgentConfig(agent: string, deps: OuroCliDeps): boolean {
  return fs.existsSync(path.join(agentBundleRoot(agent, deps), "agent.json"))
}

/** Nothing to check against without a bundles root, which the real CLI always has. */
function isUnknownAgent(agent: string, deps: OuroCliDeps): boolean {
  return deps.bundlesRoot !== undefined && !hasAgentConfig(agent, deps)
}

/** `clone` names the agent it brings. The rest answer for a missing agent themselves: `vault item get` must deny before it says who exists, `logs prune` cleans up after an agent that is gone, and a hook never fails the coding tool that calls it. */
const CHECKS_ITS_OWN_AGENT = new Set<OuroCliCommand["kind"]>(["clone", "daemon.up", "daemon.stop", "doctor", "daemon.logs.prune", "vault.item.get", "hook"])

/** These find an ouro-v2 agent whatever case its name is typed in, also on a disk that tells cases apart. */
const TAKES_ANY_CASE = new Set<OuroCliCommand["kind"]>(["message.send", "provider.status", "repair"])

/** Refuses a name no agent here has, before a command answers for it as if it were empty or makes it a folder. */
function refuseUnknownAgent(command: ResolvedOuroCliCommand, deps: OuroCliDeps): void {
  if (CHECKS_ITS_OWN_AGENT.has(command.kind) || (command.kind === "migrate-to-desk" && command.root)) return
  const named = command.kind === "message.send" ? command.to : "agent" in command ? command.agent : undefined
  // SerpentGuide hatches agents from inside Ouro and has no bundle here; its commands say what it can't do.
  if (!named || named === "SerpentGuide" || !isUnknownAgent(named, deps)) return
  const bundlesRoot = deps.bundlesRoot!
  const here = fs.existsSync(bundlesRoot) ? fs.readdirSync(bundlesRoot)
    .filter((entry) => entry.endsWith(".ouro"))
    .map((entry) => entry.slice(0, -".ouro".length))
    .filter((agent) => hasAgentConfig(agent, deps))
    .sort((left, right) => left.localeCompare(right)) : []
  if (TAKES_ANY_CASE.has(command.kind) && here.some((agent) => agent.toLowerCase() === named.toLowerCase() && runsOnV2(agent, deps))) return
  throw noSuchAgent(named, here)
}

type McpCommand = Extract<OuroCliCommand, { kind: "mcp.list" | "mcp.call" | "desk" }>

/**
 * The ouro-v2 agent whose MCP servers a command is for, or null when it goes to v1's daemon. On a machine with an agent
 * on v1, a command that names none still goes there, to that daemon's own choice.
 */
async function v2AgentForMcp(command: McpCommand, deps: OuroCliDeps): Promise<string | null> {
  const named = command.agent ?? runtimeContextAgentName(deps)
  if (named && runsOnV2(named, deps)) return named
  const onV2 = agentsOnV2OnlyMachine(deps.bundlesRoot ?? getAgentBundlesRoot())
  if (onV2.length === 0) return null
  // v1's daemon answers for an agent on v1 that it doesn't count as its own yet, such as one with no vault.
  if (named && fs.existsSync(agentBundleRoot(named, deps))) return null
  if (named) throw noSuchAgent(named, onV2)
  const picked = await resolveMissingAgentName(deps, "throw", onV2)
  if (!picked.ok) throw Object.assign(new Error(picked.message), { code: picked.code })
  return picked.agent
}

/** Lists or calls an ouro-v2 agent's MCP servers with ouro-v2, which needs no daemon for it and prints the answer. */
async function mcpFromV2(agent: string, command: McpCommand, deps: OuroCliDeps): Promise<string> {
  const call = command.kind === "desk"
    ? { server: deskServer(command), tool: command.tool, args: JSON.stringify(command.toolArgs) }
    : command.kind === "mcp.call" ? command : undefined
  // ouro-v2 reads how far the turn is trusted, and nothing else about it, so the rest is checked before it goes there.
  const turn = process.env.OURO_TURN
  if (call && turn !== undefined) {
    let args: Record<string, unknown> = {}
    try { args = JSON.parse(call.args ?? "{}") as Record<string, unknown> } catch { /* ouro-v2 says what is wrong with them */ }
    const [{ mcpToolName }, { guardShellMcpCall }] = await Promise.all([import("../../repertoire/mcp-tools"), import("../../repertoire/mcp-write-guard")])
    const surfacedName = mcpToolName(call.server, call.tool)
    const { rejected } = await guardShellMcpCall({ turn, server: call.server, tool: call.tool, surfacedName, inputSchema: undefined, args })
    if (rejected !== undefined) {
      deps.writeStdout(rejected)
      deps.setExitCode?.(1)
      return rejected
    }
  }
  const words = call ? ["mcp", "call", call.server, call.tool] : ["mcp", "list"]
  const given = call?.args ? ["--args", call.args] : []
  const json = command.kind !== "desk" && command.json ? ["--json"] : []
  const bundleRoot = agentBundleRoot(agent, deps)
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = await (deps.runV2Command ?? runV2Command)(words.slice(0, 2).join(" "), [...words, ...given, "--bundle", bundleRoot, ...json])
  // The error is logged too, so it leaves the arguments out: they may be private.
  if (exitCode === null) throw v2Missing(`${agent} runs on ouro-v2`, "its MCP servers can't be reached")
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return ""
}

/** The server a coding tool starts for the agent, as this Node process runs it. An ouro-v2 agent has no v1 socket. */
function mcpServeArgs(agent: string, socketPath: string, deps: OuroCliDeps): string[] {
  const args = [path.join(__dirname, "ouro-bot-entry.js"), "mcp-serve", "--agent", agent]
  return runsOnV2(agent, deps) ? args : [...args, "--socket", socketPath]
}

/** What does the same job for an agent on v1, by the ouro-v2 command's name; the agent's name goes last. */
const V1_INSTEAD: Readonly<Record<string, string>> = {
  "sessions": "session list --agent",
  "run-turn": 'msg "<message>" --why "<who asked you, and what they said>" --to',
  "friction add": 'desk friction add "<what got in the way>" --agent',
  "migrate-arc": "migrate-arc --agent",
  "bundle inspect": "bundle inspect --agent",
}

/** What ouro-v2 also does for an agent still on v1, when it is named: looking at it, and moving it over. */
const FOR_V1_TOO: ReadonlySet<string> = new Set(["migrate-arc", "bundle inspect"])

/** Lists the models a v1 agent can use. ouro-v2 answers for its own agents. */
async function listV1Models(agent: string, args: string[], deps: OuroCliDeps): Promise<string> {
  const json = args.includes("--json")
  const extra = args.filter((word) => word !== "--json")
  if (extra.length > 0) {
    throw Object.assign(new Error(`${agent} runs on v1, where \`ouro models\` only lists models and takes no ${extra[0]}. ${extra.includes("--test") ? `To test the models it has, run: ouro auth verify --agent ${shellArg(agent)}` : `To move it to a model, run: ouro use --agent ${shellArg(agent)} --lane <outward|inner> --provider <provider> --model <model>`}`), { code: "needs-v2" })
  }
  const { config } = readAgentConfigForAgent(agent, deps.bundlesRoot, "checked")
  const provider = config.humanFacing.provider
  if (provider !== "github-copilot") {
    throw Object.assign(new Error(`ouro can't list ${provider}'s models for an agent on v1; ${provider}'s own documentation lists them. To move ${agent} to one, run: ouro use --agent ${shellArg(agent)} --lane <outward|inner> --provider ${provider} --model <model>`), { code: "models-unavailable" })
  }
  const silent = (): void => {}
  const progress = createHumanCommandProgress(json ? { ...deps, writeStdout: silent, writeRaw: silent } : deps, "models")
  const writeMessage = (message: string): string => {
    progress.end()
    deps.writeStdout(message)
    return message
  }
  try {
    progress.startPhase("reading github-copilot credentials")
    const credential = await readProviderCredentialRecord(agent, "github-copilot", deps, {
      onProgress: (message) => progress.updateDetail(message),
    })
    const ghConfig: Record<string, string | number> = credential.ok
      ? { ...credential.record.config, ...credential.record.credentials }
      : {}
    if (!credential.ok || typeof ghConfig.githubToken !== "string" || typeof ghConfig.baseUrl !== "string") {
      progress.completePhase("reading github-copilot credentials", credential.ok ? "missing fields" : credential.reason)
      throw new Error(`github-copilot credentials not configured. Run \`ouro auth --agent ${agent} --provider github-copilot\` first.`)
    }
    progress.completePhase("reading github-copilot credentials", "found")
    const fetchFn = deps.fetchImpl ?? fetch
    progress.startPhase("listing github-copilot models")
    const models = await listGithubCopilotModels(ghConfig.baseUrl, ghConfig.githubToken, fetchFn)
    progress.completePhase("listing github-copilot models", `${models.length} model${models.length === 1 ? "" : "s"}`)
    if (json) {
      // Where `ouro-v2 models --json` puts them, so a script finds the model ids in one place for any agent.
      const lanes = { outward: config.humanFacing, inner: config.agentFacing }
      const data = { lanes, newer: [], providers: [{ provider, url: ghConfig.baseUrl, models }], unavailable: [] }
      return writeMessage(JSON.stringify({ ok: true, command: "models", data }))
    }
    if (models.length === 0) {
      return writeMessage("no models found")
    }
    const lines = ["available models:"]
    for (const m of models) {
      const caps = m.capabilities?.length ? ` (${m.capabilities.join(", ")})` : ""
      lines.push(`  ${m.id}${caps}`)
    }
    const message = lines.join("\n")
    return writeMessage(message)
  } catch (error) {
    progress.end()
    throw error
  }
}

/**
 * Whether the ouro-v2 here brings an agent itself, installing it first on a new computer that has none. An older one
 * doesn't, and `ouro` then clones it and names the steps left.
 */
async function ouroV2Clones(agent: string, deps: OuroCliDeps): Promise<boolean> {
  const { v2AgentsHere, v2Runner } = await import("./v2-lifecycle")
  const ask = v2Runner(deps)
  let help = await ask(["help", "--json"])
  // One that runs has a program somewhere else, which a second one here wouldn't update.
  if (!help && v2AgentsHere(deps).some((here) => findLiveV2Daemon(here.bundleRoot))) throw v2Missing("An agent here runs on ouro-v2", `${agent} isn't here yet`, false)
  if (!help && await getOuroV2(`${agent} isn't here yet`, deps)) help = await ask(["help", "--json"])
  return help?.exitCode === 0 && help.stdout.includes('"clone"')
}

/** Has ouro-v2 bring an agent here: it also opens the vault, starts the agent and says what stayed behind. */
async function bringWithOuroV2(command: Extract<OuroCliCommand, { kind: "clone" }>, agent: string, deps: OuroCliDeps): Promise<string> {
  const args = ["clone", command.remote, "--agent", agent, ...(command.stoppedThere ? ["--stopped-there"] : [])]
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = await (deps.runV2Command ?? runV2Command)("clone", args, { aboutAgent: agent })
  if (exitCode !== 0) deps.setExitCode?.(exitCode ?? 1)
  // 3 is an agent that runs and has something left behind.
  if ((exitCode === 0 || exitCode === 3) && deps.promptInput && canAskPerson(deps)) await offerClaudeCode(agent, deps)
  return ""
}

async function offerClaudeCode(agentName: string, deps: OuroCliDeps): Promise<void> {
  const setupAnswer = await deps.promptInput!(`\nSet up Claude Code integration? (y/n): `) ?? ""
  if (setupAnswer.trim().toLowerCase() !== "y") return
  emitNervesEvent({ component: "daemon", event: "daemon.clone_chain_setup", message: "chaining dev tool setup from clone flow", meta: { agentName } })
  try {
    await runOuroCli(["setup", "--tool", "claude-code", "--agent", agentName], deps)
  /* v8 ignore start -- chained command failures: defensive catch @preserve */
  } catch (e) {
    deps.writeStdout(`dev tool setup failed: ${e instanceof Error ? e.message : String(e)}\nYou can retry later with: ouro setup --tool claude-code --agent ${agentName}`)
  }
  /* v8 ignore stop */
}

/** The bundle a line names itself, with --bundle. */
function bundleNamed(args: string[]): string | undefined {
  const at = args.findIndex((word) => word === "--bundle" || word.startsWith("--bundle="))
  const named = args[at]?.startsWith("--bundle=") ? args[at].slice("--bundle=".length) : args[at + 1]
  return at < 0 || !named ? undefined : path.resolve(named)
}

/** Whether v1's daemon runs here, or launchd is about to start it again. A busy one can miss a single check. */
async function v1Runs(deps: OuroCliDeps): Promise<boolean> {
  if (deps.v1JobLoaded?.()) return true
  for (let tries = 0; tries < 3; tries += 1) if (await deps.checkSocketAlive(deps.socketPath)) return true
  return false
}

/** Runs a command ouro-v2 does, on the agent named or picked, and leaves the output and exit code to ouro-v2. */
async function handToV2(command: Extract<OuroCliCommand, { kind: "v2.run" | "v2.read" | "v2.keep" }>, deps: OuroCliDeps): Promise<string> {
  const { name } = command
  const namesBundle = command.args.some((word) => word === "--bundle" || word.startsWith("--bundle="))
  const forMachine = CLI_COMMANDS.find((declared) => declared.name === name)?.v2 === "machine"
  const fleet = command.kind === "v2.run" && command.fleet === true
  const agent = namesBundle || forMachine || fleet ? undefined : await agentForV2Command(command, deps)
  const onV1 = agent !== undefined && !runsOnV2(agent, deps)
  if (onV1 && name === "models") return listV1Models(agent, command.args.slice(1), deps)
  const moving = name === "migrate-arc" ? (onV1 ? agentBundleRoot(agent, deps) : bundleNamed(command.args)) : undefined
  const fromV1 = moving !== undefined && !runsOnOuroV2(moving)
  const movingName = moving === undefined ? "" : path.basename(moving, ".ouro")
  // v1 would go on answering the same people and writing the records being moved.
  const other = fromV1 ? otherV1Machine(moving) : null
  if (other) {
    throw Object.assign(new Error(`v1 may still run ${movingName} on ${other.name}, and both would answer the same people. Nothing was changed. ${other.present
      ? `Stop v1 there, take that machine out of \`presence\` in ${movingName}'s agent.json, then run this again.`
      : `Run this on that machine instead, or bring the agent here first: ouro move ${shellArg(movingName)} here`}`), { code: "v1-elsewhere" })
  }
  if (fromV1 && await v1Runs(deps)) {
    throw Object.assign(new Error(`${movingName} runs on v1, and v1 is running here. Nothing was changed. Stop it first, which stops every agent on v1 here: ouro stop --v1\nThen run this again. \`ouro up\` starts the agents that belong here afterwards.`), { code: "v1-running" })
  }
  const args = agent ? [...command.args, "--bundle", agentBundleRoot(agent, deps)] : fleet && command.agent ? [...command.args, "--agent", command.agent] : command.args
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const runV2 = deps.runV2Command ?? runV2Command
  let exitCode = await runV2(name, args)
  if (exitCode === null && fromV1 && await getOuroV2(`\`ouro ${name}\` can't run`, deps, (line) => (command.args.includes("--json") ? deps.writeStderr?.(line) : deps.writeStdout(line)))) exitCode = await runV2(name, args)
  // ouro-v2 makes its database first and marks the bundle last. Left without the mark, it would pass for a moved agent.
  if (fromV1 && exitCode !== 0 && readJsonObject(path.join(moving, "bundle-meta.json")).engine !== "rust-v2") {
    for (const end of ["", "-wal", "-shm"]) fs.rmSync(path.join(moving, "state", `ouro.db${end}`), { force: true })
  }
  if (exitCode === null) {
    // The error is logged too, so it leaves out what was typed: that may be what someone searched an agent's memory for.
    throw v2Missing(`ouro-v2 does \`ouro ${name}\``, "it can't run", ...(agent ? [] : [false]))
  }
  // One that was only starting before chose its agents already.
  if (fromV1 && exitCode === 0 && await v1Runs(deps)) deps.writeStderr?.(`v1 started while ${movingName} was moved, and may still run it. Before \`ouro up\`, run: ouro stop --v1`)
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return ""
}

async function agentForV2Command({ name, args, agent: named }: Extract<OuroCliCommand, { kind: "v2.run" | "v2.read" | "v2.keep" }>, deps: OuroCliDeps): Promise<string | undefined> {
  const here = await listCliAgents(deps)
  const onV2 = here.filter((agent) => runsOnV2(agent, deps))
  // `models` lists for agents on v1 too, and changes the model only for those on ouro-v2.
  const changesModel = args.some((word) => word === "--use" || word.startsWith("--use="))
  const usable = name === "models" && (!changesModel || onV2.length === 0) ? here : onV2
  const choices = onV2.length > 0 ? `Agents here that run on ouro-v2: ${onV2.join(", ")}.` : "No agent here runs on ouro-v2."
  let agent = named
  if (!agent) {
    // A backup given as a file needs no agent; one given by name is looked for in the agent's own backups.
    const file = CLI_COMMANDS.find((declared) => declared.name === name)?.v2 === "agent-unless-file"
      && args.slice(name.split(" ").length).some((word) => !word.startsWith("-") && (word.includes("/") || fs.existsSync(word)))
    if (file) return onV2.length === 1 ? onV2[0] : undefined
    const onV1 = V1_INSTEAD[name] ? ` For an agent on v1, run: ouro ${V1_INSTEAD[name]} <name>` : ""
    if (usable.length === 0 && name === "models") throw Object.assign(new Error(noAgentsFoundMessage()), { code: "no-agent" })
    if (usable.length === 0) throw Object.assign(new Error(`\`ouro ${name}\` works for agents that run on ouro-v2. ${choices}${onV1}`), { code: "no-agent" })
    const picked = await resolveMissingAgentName(deps, "throw", usable)
    if (!picked.ok) throw Object.assign(new Error(`${picked.message}${FOR_V1_TOO.has(name) ? onV1 : ""}`), { code: picked.code })
    agent = picked.agent
  }
  if (usable.includes(agent) || runsOnV2(agent, deps)) return agent
  if (!fs.existsSync(agentBundleRoot(agent, deps))) throw Object.assign(new Error(`There is no agent named ${agent} here. ${choices}`), { code: "no-agent" })
  if (name === "models" || FOR_V1_TOO.has(name)) return agent
  const instead = V1_INSTEAD[name] ? ` For ${agent}, run: ouro ${V1_INSTEAD[name]} ${shellArg(agent)}` : ""
  throw Object.assign(new Error(`\`ouro ${name}\` works for agents that run on ouro-v2, and ${agent} runs on v1. ${choices}${instead}`), { code: "needs-v2" })
}

/** The command that makes `agent` pick up a change to its settings. */
function startCommand(agent: string, deps: OuroCliDeps): string {
  const bundleRoot = agentBundleRoot(agent, deps)
  if (findLiveV2Daemon(bundleRoot)) return `ouro restart --agent ${shellArg(agent)}`
  return isV2Bundle(bundleRoot) ? `ouro up --agent ${shellArg(agent)}` : "ouro up"
}

const V2_SENSE_SETUP = "https://github.com/ourostack/ouroboros/blob/main/docs/migrations/v1-to-v2-cutover.md#phase-3-starting-the-v2-daemon--native-senses"

function daemonUnavailableStatusJsonOutput(socketPath: string, healthFilePath?: string): string {
  return JSON.stringify({
    ok: false,
    error: "daemon unavailable",
    socketPath,
    ...(healthFilePath ? { healthFilePath } : {}),
  }, null, 2)
}

function daemonTimeoutStatusJsonOutput(socketPath: string, error: unknown): string {
  return JSON.stringify({
    ok: false,
    error: "daemon timeout",
    classification: "timeout",
    code: "ETIMEDOUT",
    socketPath,
    detail: error instanceof Error ? error.message : String(error),
  }, null, 2)
}

function providerRepairCountSummary(count: number): string {
  if (count === 0) return "selected providers answered live checks"
  return `${count} ${count === 1 ? "needs" : "need"} attention`
}

function startupConfigCheckSummary(count: number): string {
  if (count === 0) return "agent config validated offline"
  return `${count} ${count === 1 ? "needs" : "need"} attention`
}

function startupProviderCheckSummary(result: StartupProviderCheckResult): string {
  if (result.source === "daemon-status" && result.degraded.length === 0) {
    return "provider readiness confirmed by daemon status"
  }
  if (result.source === "daemon-status") {
    return providerRepairCountSummary(result.degraded.length)
  }
  if (result.source === "live-provider-check") {
    return providerRepairCountSummary(result.degraded.length)
  }
  return startupConfigCheckSummary(result.degraded.length)
}

/**
 * Layer 2: human-readable summary of boot-sync-probe findings, written to
 * stdout when any non-clean finding surfaces. The order reads "blockers
 * first, then advisories" so the operator's eye lands on the actionable
 * items before the warnings.
 */
export function writeSyncProbeSummary(
  deps: Pick<OuroCliDeps, "writeStdout">,
  findings: readonly BootSyncProbeFinding[],
): void {
  const lines: string[] = ["sync probe findings:"]
  const sortKey = (f: BootSyncProbeFinding): number => (f.advisory ? 1 : 0)
  const sorted = [...findings].sort((a, b) => sortKey(a) - sortKey(b) || a.agent.localeCompare(b.agent))
  for (const finding of sorted) {
    const severity = finding.advisory ? "warn" : "block"
    lines.push(`  [${severity}] ${finding.agent}: ${finding.classification} — ${finding.error.split("\n")[0]}`)
  }
  deps.writeStdout(lines.join("\n"))
}

/** What the boot probe saw in each bundle: paused, busy, or commits ahead and behind. */
export function writeSyncProbeStatuses(
  deps: Pick<OuroCliDeps, "writeStdout">,
  statuses: readonly BootSyncProbeStatus[],
): void {
  deps.writeStdout(["sync status:", ...statuses.map((status) => `  ${status.agent}: ${status.text}`)].join("\n"))
}

function bootPhasePlan(_daemonAlive: boolean): readonly string[] {
  return ["update check", "system setup", "sync probe", "starting daemon", "provider checks", "final daemon check"]
}

const FINAL_DAEMON_HEALTH_SETTLE_TIMEOUT_MS = 90_000
const FINAL_DAEMON_HEALTH_SETTLE_POLL_INTERVAL_MS = 500

/**
 * Layer 2: brief, scannable summary of a boot-sync-probe finding for the
 * progress reporter. Renderer-style hints (full repair guidance) live in
 * `inner-status.ts` / `startup-tui.ts` consumers; this helper is just for
 * the progress phase blurb.
 */
export function summarizeSyncProbeFindings(findings: readonly BootSyncProbeFinding[]): string {
  if (findings.length === 0) return "all sync-enabled bundles healthy"
  const blocking = findings.filter((f) => !f.advisory).length
  const advisory = findings.filter((f) => f.advisory).length
  const parts: string[] = []
  if (blocking > 0) parts.push(`${blocking} blocking`)
  if (advisory > 0) parts.push(`${advisory} advisory`)
  return `${findings.length} finding${findings.length === 1 ? "" : "s"} (${parts.join(", ")})`
}

export function createHumanCommandProgress(deps: OuroCliDeps, commandName: string): CommandProgress {
  return new CommandProgress({
    write: deps.writeRaw ?? deps.writeStdout,
    isTTY: deps.isTTY ?? false,
    now: deps.now ?? (() => Date.now()),
    autoRender: true,
    eventScope: "command",
    commandName,
  })
}

export async function runCommandProgressPhase<T>(
  progress: CommandProgress,
  label: string,
  run: (report: (detail: string) => void) => T | Promise<T>,
  detail: (result: T) => string,
): Promise<T> {
  progress.startPhase(label)
  try {
    const result = await Promise.resolve(run((step) => progress.updateDetail(step)))
    progress.completePhase(label, detail(result))
    return result
  } catch (error) {
    progress.failPhase(label, "failed")
    throw error
  }
}

function daemonProgressSummary(result: EnsureDaemonResult): string {
  if (result.alreadyRunning) return "already running"
  if (result.message.includes("replaced")) return "replacement answered"
  return "background service answered"
}

interface FinalDaemonCheckResult {
  ok: boolean
  summary: string
  message?: string
  retryable?: boolean
  reason?: string
  /** The daemon answered and runs, but its health blocks handoff. */
  healthRefusal?: boolean
}

function finalDaemonFailureMessage(deps: OuroCliDeps, reason: string): string {
  const lines = [`background service stopped before boot finished: ${reason}`]
  const recentLogLines = deps.readRecentDaemonLogLines?.(DEFAULT_DAEMON_STARTUP_LOG_LINES) ?? []
  if (recentLogLines.length > 0) {
    lines.push("recent daemon logs:")
    lines.push(...recentLogLines.map((line) => `  ${line}`))
  }
  lines.push("Run `ouro up` again or `ouro doctor` for a deeper diagnosis.")
  return lines.join("\n")
}

async function verifyDaemonReadyForHandoff(
  deps: OuroCliDeps,
  options: {
    allowDegradedHealth?: boolean
    settleTimeoutMs: number
    settlePollIntervalMs: number
    onSettling?: (reason: string) => void
  },
): Promise<FinalDaemonCheckResult> {
  const settleTimeoutMs = options.settleTimeoutMs
  const settlePollIntervalMs = options.settlePollIntervalMs
  const settleDeadlineMs = cliNowMs(deps) + settleTimeoutMs
  for (;;) {
    const result = await verifyDaemonReadyForHandoffOnce(deps, options)
    if (result.ok || !result.retryable || settleTimeoutMs === 0) return result
    if (cliNowMs(deps) >= settleDeadlineMs) {
      const reason = result.reason as string
      return {
        ...result,
        message: finalDaemonFailureMessage(
          deps,
          `${reason} after waiting ${Math.ceil(settleTimeoutMs / 1_000)}s`,
        ),
      }
    }
    const reason = result.reason as string
    options.onSettling?.(reason)
    await cliSleep(deps, settlePollIntervalMs)
  }
}

async function verifyDaemonReadyForHandoffOnce(
  deps: OuroCliDeps,
  options: { allowDegradedHealth?: boolean } = {},
): Promise<FinalDaemonCheckResult> {
  const socketAlive = await deps.checkSocketAlive(deps.socketPath)
  if (!socketAlive) {
    const reason = "the daemon socket is no longer answering"
    return {
      ok: false,
      summary: "background service stopped",
      message: finalDaemonFailureMessage(deps, reason),
      retryable: true,
      reason,
    }
  }

  try {
    const response = await deps.sendCommand(deps.socketPath, { kind: "daemon.status" })
    if (!response.ok) {
      const reason = response.error ?? response.message ?? "daemon status did not answer cleanly"
      return {
        ok: false,
        summary: "daemon status did not answer",
        message: finalDaemonFailureMessage(deps, reason),
      }
    }

    const payload = parseStatusPayload(response.data)
    if (!payload) {
      return {
        ok: true,
        summary: "daemon answered",
      }
    }
    if (payload.overview.daemon !== "running") {
      return {
        ok: false,
        summary: `daemon reported ${payload.overview.daemon}`,
        message: finalDaemonFailureMessage(
          deps,
          `the daemon reported state ${payload.overview.daemon}`,
        ),
      }
    }
    if (payload.overview.health !== "ok") {
      const details = finalHandoffBlockers(payload).map((blocker) => blocker.text)
      const detail = details.length > 0 ? `; ${details.join("; ")}` : ""
      if (options.allowDegradedHealth) {
        return {
          ok: true,
          summary: `runtime health ${payload.overview.health}`,
        }
      }
      if (details.length === 0) {
        return {
          ok: true,
          summary: "daemon answered with advisory health warnings",
        }
      }
      const reason = `runtime health is ${payload.overview.health}${detail}`
      return {
        ok: false,
        summary: `daemon health ${payload.overview.health}`,
        message: finalDaemonFailureMessage(deps, reason),
        retryable: true,
        reason,
        healthRefusal: true,
      }
    }
    const workerCount = payload.workers.length
    return {
      ok: true,
      summary: workerCount === 0
        ? "daemon answered"
        : `${workerCount} worker${workerCount === 1 ? "" : "s"} still answering`,
    }
  } catch (error) {
    return {
      ok: false,
      summary: "daemon status did not answer",
      message: finalDaemonFailureMessage(
        deps,
        error instanceof Error ? error.message : String(error),
      ),
    }
  }
}

async function checkProviderHealthBeforeChat(
  agentName: string,
  deps: OuroCliDeps,
): Promise<{ ok: true } | { ok: false; output: string }> {
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  const result = await checkAgentProviderHealth(agentName, bundlesRoot, deps, undefined, { tryBackups: true })
  if (result.backup) {
    deps.writeStdout(`${result.error}\n      answering on the backup: ${result.backup.provider} / ${result.backup.model}`)
    return { ok: true }
  }
  if (!result.ok) {
    const output = `${result.error}\n${result.fix ? `      fix:   ${result.fix}` : ""}`
    deps.writeStdout(output)
    return { ok: false, output }
  }
  return { ok: true }
}

function interactiveHumanSurfaceEnabled(deps: OuroCliDeps): boolean {
  return !!deps.promptInput && (deps.isTTY ?? process.stdout.isTTY === true)
}

function ttyBoardEnabled(deps: OuroCliDeps): boolean {
  return deps.isTTY ?? process.stdout.isTTY === true
}

function renderCommandBoard(
  deps: OuroCliDeps,
  options: {
    title: string
    subtitle: string
    summary: string
    sections: TerminalSection[]
    actions?: import("./terminal-ui").TerminalAction[]
  },
): string {
  return renderHumanCommandBoard({
    title: options.title,
    subtitle: options.subtitle,
    summary: options.summary,
    isTTY: true,
    columns: deps.stdoutColumns ?? process.stdout.columns,
    sections: options.sections,
    actions: options.actions,
  }).trimEnd()
}

function writeConnectorIntro(
  deps: OuroCliDeps,
  options: {
    title: string
    subtitle: string
    summary: string
    sections: TerminalSection[]
    fallbackLines: string[]
  },
): void {
  const text = ttyBoardEnabled(deps)
    ? renderCommandBoard(deps, {
        title: options.title,
        subtitle: options.subtitle,
        summary: options.summary,
        sections: options.sections,
      })
    : options.fallbackLines.join("\n")
  deps.writeStdout(text)
}

function formatLocalUnlockStoreLine(store: { kind: string; secure: boolean }): string {
  const how = store.kind === "sealed-file" ? " (encrypted to this machine and user)" : store.secure ? "" : " (explicit plaintext fallback)"
  return `local unlock store: ${store.kind}${how}`
}

function writeCommandOutcome(
  deps: OuroCliDeps,
  options: {
    title: string
    subtitle: string
    summary: string
    sections: TerminalSection[]
    fallbackLines: string[]
  },
): string {
  const message = ttyBoardEnabled(deps)
    ? renderCommandBoard(deps, {
        title: options.title,
        subtitle: options.subtitle,
        summary: options.summary,
        sections: options.sections,
      })
    : options.fallbackLines.join("\n")
  deps.writeStdout(message)
  return message
}

function writeCapabilityOutcome(
  deps: OuroCliDeps,
  options: {
    subtitle: string
    summary: string
    whatChanged: string[]
    nextMoves: string[]
    fallbackLines: string[]
  },
): string {
  return writeCommandOutcome(deps, {
    title: "Capability connected",
    subtitle: options.subtitle,
    summary: options.summary,
    sections: [
      {
        title: "What changed",
        lines: options.whatChanged,
      },
      {
        title: "Next moves",
        lines: options.nextMoves,
      },
    ],
    fallbackLines: options.fallbackLines,
  })
}

function writeCapabilityAttention(
  deps: OuroCliDeps,
  options: {
    subtitle: string
    summary: string
    whatChanged: string[]
    nextMoves: string[]
    fallbackLines: string[]
  },
): string {
  return writeCommandOutcome(deps, {
    title: "Capability needs attention",
    subtitle: options.subtitle,
    summary: options.summary,
    sections: [
      {
        title: "What changed",
        lines: options.whatChanged,
      },
      {
        title: "Next moves",
        lines: options.nextMoves,
      },
    ],
    fallbackLines: options.fallbackLines,
  })
}

async function promptForNamedAgent(
  title: string,
  subtitle: string,
  agents: string[],
  deps: OuroCliDeps,
): Promise<string> {
  if (!deps.promptInput) throw new Error("agent selection requires interactive input")
  /* v8 ignore start -- daemon-cli tests cover both board and plain prompt selection paths; V8 undercounts this tiny helper's compact fallback branch @preserve */
  const prompt = interactiveHumanSurfaceEnabled(deps)
    ? renderAgentPickerScreen({
        title,
        subtitle,
        agents,
        isTTY: true,
        columns: deps.stdoutColumns ?? process.stdout.columns,
      })
    : `${title}\n${agents.map((agent, index) => `${index + 1}. ${agent}`).join("\n")}\nChoose [1-${agents.length}] or type a name: `
  const selected = resolveNamedAgentSelection(await deps.promptInput(prompt), agents)
  if (!selected) throw new Error("Invalid selection")
  /* v8 ignore stop */
  return selected
}

function authVerifyItemFor(
  agent: string,
  provider: AgentProvider,
  status: string,
): HumanReadinessItem {
  if (status === "ok") {
    return {
      key: `provider:${provider}`,
      title: provider,
      status: "ready",
      summary: `${provider}: ok`,
      detailLines: [],
      actions: [],
    }
  }

  return {
    key: `provider:${provider}`,
    title: provider,
    status: "needs attention",
    summary: `${provider}: ${status}`,
    detailLines: [],
    actions: [
      {
        label: `Refresh ${provider} credentials`,
        actor: "human-required",
        command: `ouro auth --agent ${agent} --provider ${provider}`,
        recommended: true,
      },
    ],
  }
}

export function mergeStartupStability(
  stability: EnsureDaemonResult["stability"],
  extraDegraded: Array<{ agent: string; errorReason: string; fixHint: string }>,
): EnsureDaemonResult["stability"] {
  if (extraDegraded.length === 0) return stability
  const degradedByAgent = new Map<string, { agent: string; errorReason: string; fixHint: string }>()
  for (const entry of stability?.degraded ?? []) degradedByAgent.set(entry.agent, entry)
  for (const entry of extraDegraded) degradedByAgent.set(entry.agent, entry)
  const degraded = [...degradedByAgent.values()]
  const stable: string[] = []
  for (const agent of stability?.stable ?? []) {
    if (!degradedByAgent.has(agent)) stable.push(agent)
  }
  return { stable, degraded }
}

interface DaemonStartupFailure {
  reason: string
  retryable: boolean
  includeRecentLogs?: boolean
}

export async function ensureDaemonRunning(
  deps: OuroCliDeps,
  options: {
    initialAlive?: boolean
    /** Only `ouro up` finishes cleanly while a detached helper replaces the daemon; other callers need a daemon now. */
    acceptRuntimeReplacementHandoff?: boolean
  } = {},
): Promise<EnsureDaemonResult> {
  const readLatestDaemonStartupEvent = () => {
    try {
      // The daemon writes structured events to daemon.ndjson in the first
      // agent bundle's state/daemon/logs/ directory. Read the last line to
      // surface what it's currently doing (e.g., "starting auto-start agents").
      const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
      if (!fs.existsSync(bundlesRoot)) return null
      const agents = fs.readdirSync(bundlesRoot).filter((d) => d.endsWith(".ouro"))
      for (const agent of agents) {
        const logPath = path.join(bundlesRoot, agent, "state", "daemon", "logs", "daemon.ndjson")
        if (!fs.existsSync(logPath)) continue
        const stat = fs.statSync(logPath)
        if (stat.size === 0) continue
        // Only read logs from the last 30 seconds (daemon just started)
        const mtime = stat.mtimeMs
        if (Date.now() - mtime > 30_000) continue
        const buf = Buffer.alloc(4096)
        const fd = fs.openSync(logPath, "r")
        let bytesRead = 0
        try {
          const readFrom = Math.max(0, stat.size - 4096)
          bytesRead = fs.readSync(fd, buf, 0, 4096, readFrom)
        } finally {
          fs.closeSync(fd)
        }
        const lines = buf.subarray(0, bytesRead).toString("utf-8").trim().split("\n").filter(Boolean)
        const last = lines[lines.length - 1]
        if (!last) continue
        const parsed = JSON.parse(last)
        return parsed.message ?? null
      }
    } catch {
      // Best effort only.
    }
    return null
  }

  let alive: boolean
  if (typeof options.initialAlive === "boolean") {
    alive = options.initialAlive
  } else {
    alive = await deps.checkSocketAlive(deps.socketPath)
  }
  if (alive) {
    const localRuntime = getRuntimeMetadata()
    const localManagedAgents = managedAgentsSignature(listHomeBundleAgents({
      bundlesRoot: deps.bundlesRoot ?? getAgentBundlesRoot(),
    }))
    let runningRuntimePromise: Promise<{
      version: string
      lastUpdated: string
      repoRoot: string
      configFingerprint: string
      managedAgents: string
    }> | null = null
    const fetchRunningRuntimeMetadata = async () => {
      runningRuntimePromise ??= (async () => {
        const status = await deps.sendCommand(deps.socketPath, { kind: "daemon.status" })
        const payload = parseStatusPayload(status.data)
        return {
          version: payload?.overview.version ?? "unknown",
          lastUpdated: payload?.overview.lastUpdated ?? "unknown",
          repoRoot: payload?.overview.repoRoot ?? "unknown",
          configFingerprint: payload?.overview.configFingerprint ?? "unknown",
          managedAgents: payload && payload.workers.length > 0
            ? managedAgentsSignature(payload.workers.map((worker) => worker.agent))
            : "unknown",
        }
      })()
      return runningRuntimePromise
    }

    const runtimeResult = await ensureCurrentDaemonRuntime({
      socketPath: deps.socketPath,
      localVersion: localRuntime.version,
      localLastUpdated: localRuntime.lastUpdated,
      localRepoRoot: localRuntime.repoRoot,
      localConfigFingerprint: localRuntime.configFingerprint,
      localManagedAgents,
      fetchRunningVersion: async () => (await fetchRunningRuntimeMetadata()).version,
      fetchRunningRuntimeMetadata,
      stopDaemon: async () => {
        await deps.sendCommand(deps.socketPath, { kind: "daemon.stop" })
      },
      prepareDaemonRuntimeReplacement: deps.prepareDaemonRuntimeReplacement,
      handOffRuntimeReplacement: deps.handOffDaemonRuntimeReplacement,
      cleanupStaleSocket: deps.cleanupStaleSocket,
      startDaemonProcess: deps.startDaemonProcess,
      checkSocketAlive: deps.checkSocketAlive,
      onProgress: deps.reportDaemonStartupPhase,
      now: deps.now,
      waitForDaemonStartup: async ({ pid, bootStartedAtMs }) => {
        const startupFailure = await waitForDaemonStartup(deps, {
          bootStartedAtMs,
          pid,
          serviceLabel: "replacement background service",
          readLatestDaemonEvent: readLatestDaemonStartupEvent,
        })
        return startupFailure
          ? { ok: false, reason: startupFailure.reason }
          : { ok: true }
      },
    })
    if (!runtimeResult.ok) {
      return {
        ok: false,
        alreadyRunning: runtimeResult.alreadyRunning,
        message: runtimeResult.message,
        verifyStartupStatus: runtimeResult.verifyStartupStatus,
        startedPid: runtimeResult.startedPid,
        startupFailureReason: runtimeResult.startupFailureReason ?? null,
      }
    }
    if (runtimeResult.handedOff) {
      // The old daemon is about to stop; polling it would only watch it go.
      if (!options.acceptRuntimeReplacementHandoff) {
        return {
          ok: false,
          alreadyRunning: true,
          handedOff: true,
          message: `${runtimeResult.message}; run this command again once the replacement answers`,
          verifyStartupStatus: false,
          startedPid: null,
          startupFailureReason: "the background service is being replaced by a detached helper",
        }
      }
      return {
        ok: true,
        alreadyRunning: true,
        handedOff: true,
        message: runtimeResult.message,
        verifyStartupStatus: false,
        startedPid: null,
        startupFailureReason: null,
      }
    }

    const stability = await pollDaemonStartup({
      sendCommand: deps.sendCommand,
      socketPath: deps.socketPath,
      daemonPid: runtimeResult.startedPid ?? null,
      /* v8 ignore next -- thin wrapper: real stdout fallback injected by default deps @preserve */
      writeRaw: deps.writeRaw ?? ((text) => process.stdout.write(text)),
      /* v8 ignore next -- thin wrapper: real stdout TTY detection injected by default deps @preserve */
      isTTY: deps.isTTY ?? process.stdout.isTTY === true,
      isProcessAlive: deps.isProcessAlive,
      /* v8 ignore next -- thin wrapper: real Date.now fallback injected by default deps @preserve */
      now: deps.now ?? (() => Date.now()),
      /* v8 ignore next -- thin wrapper: real setTimeout fallback injected by default deps @preserve */
      sleep: deps.sleep ?? ((ms) => new Promise((resolve) => setTimeout(resolve, ms))),
      /* v8 ignore start -- daemon log tail + pid check: reads real filesystem, tested via deployment @preserve */
      readLatestDaemonEvent: readLatestDaemonStartupEvent,
      /* v8 ignore stop */
      onProgress: deps.reportDaemonStartupPhase,
      render: !deps.reportDaemonStartupPhase,
    })

    return {
      ok: true,
      alreadyRunning: runtimeResult.alreadyRunning,
      message: runtimeResult.message,
      verifyStartupStatus: runtimeResult.verifyStartupStatus,
      startedPid: runtimeResult.startedPid,
      startupFailureReason: null,
      stability,
    }
  }

  const retryLimit = deps.startupRetryLimit ?? DEFAULT_DAEMON_STARTUP_RETRY_LIMIT
  let lastFailure: DaemonStartupFailure = {
    reason: "daemon failed before the startup monitor recorded a failure",
    retryable: false,
  }
  let lastPid: number | null = null

  for (let attempt = 0; attempt <= retryLimit; attempt += 1) {
    deps.reportDaemonStartupPhase?.("starting a fresh background service")
    deps.reportDaemonStartupPhase?.("waiting for the new background service to answer")
    deps.cleanupStaleSocket(deps.socketPath)

    const bootStartedAtMs = (deps.now ?? Date.now)()
    const started = await deps.startDaemonProcess(deps.socketPath)
    lastPid = started.pid ?? null

    const startupFailure = await waitForDaemonStartup(deps, {
      bootStartedAtMs,
      pid: lastPid,
      serviceLabel: "new background service",
      readLatestDaemonEvent: readLatestDaemonStartupEvent,
    })
    if (!startupFailure) {
      const stability = await pollDaemonStartup({
        sendCommand: deps.sendCommand,
        socketPath: deps.socketPath,
        daemonPid: lastPid,
        /* v8 ignore next -- thin wrapper: real stdout fallback injected by default deps @preserve */
        writeRaw: deps.writeRaw ?? ((text) => process.stdout.write(text)),
        /* v8 ignore next -- thin wrapper: real stdout TTY detection injected by default deps @preserve */
        isTTY: deps.isTTY ?? process.stdout.isTTY === true,
        isProcessAlive: deps.isProcessAlive,
        /* v8 ignore next -- thin wrapper: real Date.now fallback injected by default deps @preserve */
        now: deps.now ?? (() => Date.now()),
        /* v8 ignore next -- thin wrapper: real setTimeout fallback injected by default deps @preserve */
        sleep: deps.sleep ?? ((ms) => new Promise((resolve) => setTimeout(resolve, ms))),
        /* v8 ignore start -- daemon log tail + pid check: reads real filesystem, tested via deployment @preserve */
        readLatestDaemonEvent: readLatestDaemonStartupEvent,
        /* v8 ignore stop */
        onProgress: deps.reportDaemonStartupPhase,
        render: !deps.reportDaemonStartupPhase,
      })

      return {
        ok: true,
        alreadyRunning: false,
        message: `daemon started (pid ${lastPid ?? "unknown"})`,
        startupFailureReason: null,
        stability,
      }
    }

    lastFailure = startupFailure
    if (!startupFailure.retryable || attempt >= retryLimit) {
      break
    }

    deps.reportDaemonStartupPhase?.("background service startup went sideways once; trying one more time")
  }

  return {
    ok: false,
    alreadyRunning: false,
    message: formatDaemonStartupFailureMessage(lastPid, lastFailure, deps),
    startupFailureReason: lastFailure.reason,
  }
}

function hasStartupHealthMonitor(deps: OuroCliDeps): boolean {
  return !!deps.healthFilePath && !!deps.readHealthState && !!deps.readHealthUpdatedAt
}

function hasFreshCurrentBootHealthSignal(
  deps: OuroCliDeps,
  bootStartedAtMs: number,
  pid: number | null,
): boolean {
  const healthState = deps.readHealthState!(deps.healthFilePath!)
  if (!healthState) return false

  const healthUpdatedAt = deps.readHealthUpdatedAt!(deps.healthFilePath!)
  if (healthUpdatedAt === null || healthUpdatedAt < bootStartedAtMs) {
    return false
  }

  const healthStartedAtMs = Date.parse(healthState.startedAt)
  if (!Number.isFinite(healthStartedAtMs) || healthStartedAtMs < bootStartedAtMs) {
    return false
  }

  if (pid !== null && healthState.pid !== pid) {
    return false
  }

  return true
}

function formatDaemonStartupFailureMessage(
  pid: number | null,
  failure: DaemonStartupFailure,
  deps: OuroCliDeps,
): string {
  const lines = [
    `background service started (pid ${pid ?? "unknown"}) but did not finish booting: ${failure.reason}`,
  ]
  const recentLogLines = failure.includeRecentLogs === false
    ? []
    : deps.readRecentDaemonLogLines?.(DEFAULT_DAEMON_STARTUP_LOG_LINES) ?? []
  if (recentLogLines.length > 0) {
    lines.push("recent daemon logs:")
    lines.push(...recentLogLines.map((line) => `  ${line}`))
  }
  lines.push("Run `ouro logs` to watch live startup logs or `ouro doctor` for a deeper diagnosis.")
  return lines.join("\n")
}

function readFreshDaemonStartupFailure(
  deps: OuroCliDeps,
  options: { bootStartedAtMs: number; pid: number | null },
): string | null {
  const tombstone = deps.readDaemonStartupTombstone?.() ?? null
  if (!tombstone || (tombstone.reason !== PUBLIC_DAEMON_STARTUP_FAILURE_REASON && tombstone.reason !== "startupFailure")) return null
  const timestampMs = Date.parse(tombstone.timestamp)
  if (!Number.isFinite(timestampMs) || timestampMs < options.bootStartedAtMs) return null
  if (options.pid !== null && tombstone.pid !== options.pid) return null
  return tombstone.reason === PUBLIC_DAEMON_STARTUP_FAILURE_REASON
    ? tombstone.message
    : "background service failed during startup; run `ouro doctor` for diagnosis"
}

async function waitForDaemonStartup(
  deps: OuroCliDeps,
  options: {
    bootStartedAtMs: number
    pid: number | null
    serviceLabel: string
    readLatestDaemonEvent?: () => string | null
  },
): Promise<DaemonStartupFailure | null> {
  const now = deps.now ?? Date.now
  const sleep = deps.sleep ?? defaultSleep
  const timeoutMs = deps.startupTimeoutMs ?? DEFAULT_DAEMON_STARTUP_TIMEOUT_MS
  const pollIntervalMs = deps.startupPollIntervalMs ?? DEFAULT_DAEMON_STARTUP_POLL_INTERVAL_MS
  const stabilityWindowMs = deps.startupStabilityWindowMs ?? DEFAULT_DAEMON_STARTUP_STABILITY_WINDOW_MS
  const deadline = options.bootStartedAtMs + timeoutMs
  const useHealthMonitor = hasStartupHealthMonitor(deps)
  let stableSinceMs: number | null = null
  let sawSocket = false
  let missesInARow = 0

  if (!useHealthMonitor) {
    while (now() < deadline) {
      await sleep(pollIntervalMs)
      const startupFailure = readFreshDaemonStartupFailure(deps, options)
      if (startupFailure) return { reason: startupFailure, retryable: false, includeRecentLogs: false }
      if (options.pid !== null && deps.isProcessAlive && !deps.isProcessAlive(options.pid)) {
        return {
          reason: `${options.serviceLabel} exited before answering`,
          retryable: false,
          includeRecentLogs: false,
        }
      }
      const latestEvent = options.readLatestDaemonEvent?.() ?? null
      deps.reportDaemonStartupPhase?.(formatDaemonStartupProgressLine(options.serviceLabel, "waiting", latestEvent))
      if (await deps.checkSocketAlive(deps.socketPath)) return null
    }
    return {
      reason: `${options.serviceLabel} did not answer within ${Math.ceil(timeoutMs / 1000)}s`,
      retryable: false,
    }
  }

  while (now() < deadline) {
    await sleep(pollIntervalMs)
    const startupFailure = readFreshDaemonStartupFailure(deps, options)
    if (startupFailure) return { reason: startupFailure, retryable: false, includeRecentLogs: false }
    const aliveNow = await deps.checkSocketAlive(deps.socketPath)
    if (!aliveNow) {
      // null when there is no pid or no way to check it.
      const processAlive = options.pid !== null && deps.isProcessAlive ? deps.isProcessAlive(options.pid) : null
      if (processAlive === false) {
        return {
          reason: `${options.serviceLabel} exited before answering`,
          retryable: false,
          includeRecentLogs: false,
        }
      }
      if (sawSocket) {
        // The answer has to hold steady for the whole window again.
        stableSinceMs = null
        missesInARow += 1
        if (processAlive === null && missesInARow >= DAEMON_STARTUP_DISAPPEARED_MISSES) {
          return {
            reason: `${options.serviceLabel} answered once and then disappeared during startup`,
            retryable: true,
          }
        }
      }
      const latestEvent = options.readLatestDaemonEvent?.() ?? null
      deps.reportDaemonStartupPhase?.(formatDaemonStartupProgressLine(options.serviceLabel, "waiting", latestEvent))
      continue
    }

    missesInARow = 0
    if (stableSinceMs === null) stableSinceMs = now()
    if (!sawSocket) {
      sawSocket = true
      const latestEvent = options.readLatestDaemonEvent?.() ?? null
      deps.reportDaemonStartupPhase?.(formatDaemonStartupProgressLine(options.serviceLabel, "answering", latestEvent))
    }

    if (!hasFreshCurrentBootHealthSignal(deps, options.bootStartedAtMs, options.pid)) {
      const latestEvent = options.readLatestDaemonEvent?.() ?? null
      deps.reportDaemonStartupPhase?.(formatDaemonStartupProgressLine(options.serviceLabel, "answering", latestEvent))
      continue
    }

    deps.reportDaemonStartupPhase?.(formatDaemonStartupProgressLine(options.serviceLabel, "stabilizing"))
    if (stableSinceMs !== null && now() - stableSinceMs >= stabilityWindowMs) {
      return null
    }
  }

  return {
    reason: sawSocket
      ? `${options.serviceLabel} answered but this boot never published a ready signal within ${Math.ceil(timeoutMs / 1000)}s`
      : `${options.serviceLabel} did not answer within ${Math.ceil(timeoutMs / 1000)}s`,
    retryable: sawSocket,
  }
}

function defaultSleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}
// ── GitHub Copilot model helpers ──

export async function listGithubCopilotModels(
  baseUrl: string,
  token: string,
  fetchImpl: typeof fetch = fetch,
): Promise<GithubCopilotModel[]> {
  const url = `${baseUrl.replace(/\/+$/, "")}/models`
  const response = await fetchImpl(url, {
    headers: { Authorization: `Bearer ${token}`, ...COPILOT_INTEGRATION_HEADERS },
  })
  if (!response.ok) {
    throw new Error(`model listing failed (HTTP ${response.status})`)
  }
  const body = await response.json() as { data?: unknown[] } | unknown[]
  /* v8 ignore start -- response shape handling: tested via config-models.test.ts @preserve */
  const items = Array.isArray(body) ? body : (body?.data ?? []) as unknown[]
  return items.map((item) => {
    const rec = item as Record<string, unknown>
    const capabilities = Array.isArray(rec.capabilities)
      ? (rec.capabilities as unknown[]).filter((c): c is string => typeof c === "string")
      : undefined
    return {
      id: String(rec.id ?? rec.name ?? ""),
      name: String(rec.name ?? rec.id ?? ""),
      ...(capabilities ? { capabilities } : {}),
    }
  })
  /* v8 ignore stop */
}

// ── Provider credential verification ──

/* v8 ignore start -- verifyProviderCredentials: delegates to pingProvider @preserve */
async function verifyProviderCredentials(
  provider: string,
  providers: Record<string, Record<string, unknown>>,
  options: ProviderPingOptions = {},
): Promise<string> {
  const config = providers[provider]
  if (!config) return "not configured"
  try {
    const { pingProvider } = await import("../../heart/provider-ping")
    const result = await pingProvider(
      provider as AgentProvider,
      config as unknown as Parameters<typeof pingProvider>[1],
      options,
    )
    return result.ok ? "ok" : `failed (${result.message})`
  } catch (error) {
    return `failed (${error instanceof Error ? error.message : String(error)})`
  }
}
/* v8 ignore stop */

// ── Manual-clone detection ──

export interface ManualCloneCheckDeps {
  bundlesRoot: string
  promptInput?: (question: string) => Promise<string>
}

export async function checkManualCloneBundles(deps: ManualCloneCheckDeps): Promise<void> {
  if (!deps.promptInput) return

  let entries: string[]
  try {
    entries = fs.readdirSync(deps.bundlesRoot).filter((e) => e.endsWith(".ouro"))
  } catch {
    return
  }

  for (const agentDir of entries) {
    const bundlePath = path.join(deps.bundlesRoot, agentDir)
    const gitDir = path.join(bundlePath, ".git")

    // ouro-v2 syncs its own agents.
    if (!fs.existsSync(gitDir) || runsOnOuroV2(bundlePath)) continue

    // Check for remotes
    let remoteOutput: string
    try {
      remoteOutput = execFileSync("git", ["remote", "-v"], { cwd: bundlePath, stdio: "pipe" }).toString().trim()
    } catch {
      continue
    }

    if (!remoteOutput) continue

    // Check if sync is already enabled
    const agentJsonPath = path.join(bundlePath, "agent.json")
    if (fs.existsSync(agentJsonPath)) {
      try {
        const raw = fs.readFileSync(agentJsonPath, "utf-8")
        const config = JSON.parse(raw) as { sync?: { enabled?: boolean } }
        if (config.sync?.enabled) continue
      } catch {
        // Can't read agent.json — skip
        continue
      }
    }

    // Parse first remote name
    const firstLine = remoteOutput.split("\n")[0]
    /* v8 ignore next -- defensive fallback: .trim() above strips leading tabs so empty-field path is unreachable @preserve */
    const remoteName = firstLine.split("\t")[0] || "origin"

    emitNervesEvent({
      component: "daemon",
      event: "daemon.manual_clone_detected",
      message: "bundle appears to be a manually cloned git repo",
      meta: { agent: agentDir, remote: remoteName },
    })

    /* v8 ignore next -- ?? fallback: promptInput always returns string in practice @preserve */
    const answer = (await deps.promptInput(
      `Bundle ${agentDir} appears to be a git clone with a remote. Enable sync? (y/n): `,
    )) ?? ""

    if (answer.trim().toLowerCase() === "y" && fs.existsSync(agentJsonPath)) {
      const raw = fs.readFileSync(agentJsonPath, "utf-8")
      const config = JSON.parse(raw) as Record<string, unknown>
      config.sync = { enabled: true, remote: remoteName }
      fs.writeFileSync(agentJsonPath, JSON.stringify(config, null, 2) + "\n")

      emitNervesEvent({
        component: "daemon",
        event: "daemon.manual_clone_sync_enabled",
        message: "sync enabled for manually cloned bundle",
        meta: { agent: agentDir, remote: remoteName },
      })
    } else {
      emitNervesEvent({
        component: "daemon",
        event: "daemon.manual_clone_sync_skipped",
        message: "user declined sync for manually cloned bundle",
        meta: { agent: agentDir },
      })
    }
  }
}

// ── portable git ──

async function installPortableGitForCli(deps: OuroCliDeps, force: boolean): Promise<{ ok: boolean; text: string }> {
  if (!deps.installPortableGit) {
    return { ok: false, text: `no portable git for ${process.platform}-${process.arch}; install git with the host's package manager` }
  }
  try {
    const result = await deps.installPortableGit({ force })
    activatePortableGit()
    return {
      ok: true,
      text: result.status === "installed"
        ? `installed ${result.marker.gitVersion} at ${result.root}\nOuro uses it whenever this host has no git of its own.`
        : `portable git is already installed: ${result.marker.gitVersion} at ${result.root}`,
    }
  } catch (error) {
    return { ok: false, text: error instanceof Error ? error.message : String(error) }
  }
}

// ── toDaemonCommand ──

function toDaemonCommand(command: Exclude<ResolvedOuroCliCommand, import("../shepherd/operations").ShepherdOperation | { kind: "shepherd.chat" }
 | { kind: "daemon.up" } | { kind: "daemon.dev" } | { kind: "daemon.logs.prune" } | { kind: "hatch.start" } | AuthCliCommand | AuthVerifyCliCommand | ProviderCliCommand | RepairCliCommand | VaultCliCommand | DnsCliCommand | FriendCliCommand | A2ACliCommand | GatewayServeCliCommand | A2AClientCliCommand | WhoamiCliCommand | VoiceCliCommand | SessionCliCommand | ThoughtsCliCommand | ChangelogCliCommand | RollbackCliCommand | VersionCliCommand | SelfUpdateCliCommand | { kind: "update" } | AttentionCliCommand | PrivateDecisionsCliCommand | PrivateStatusCliCommand | WorkCardCliCommand | WorkSentinelCliCommand | NervesReviewCliCommand | McpServeCliCommand | AcpServeCliCommand | McpCanaryCliCommand | McpDoctorCliCommand | SetupCliCommand | HookCliCommand | HabitLocalCliCommand | DeskCliCommand | DeskAdminCliCommand | MigrateToDeskCliCommand | DoctorCliCommand | RsvpCliCommand | CloneCliCommand | SyncCliCommand | HelpCliCommand | { kind: "bluebubbles.replay" } | { kind: "bluebubbles.context-smoke" } | { kind: "bluebubbles.host" } | { kind: "bluebubbles.host.collect" } | { kind: "connect" } | { kind: "account.ensure" } | { kind: "mail.backfill-indexes" } | { kind: "mail.sync-cache" } | { kind: "mail.sweep-orphans" } | { kind: "plugin.install" } | { kind: "plugin.list" } | { kind: "plugin.remove" } | { kind: "agent.move" } | { kind: "presence.join" } | { kind: "presence.handoff" } | { kind: "presence.status" } | { kind: "presence.failover" } | { kind: "presence.location" } | { kind: "sanctuary.git-exclude" } | { kind: "service.install" } | { kind: "service.uninstall" } | { kind: "self-update.enable" } | { kind: "self-update.disable" } | { kind: "self-update.status" } | { kind: "git.install" } | { kind: "git.status" } | { kind: "v2.run" | "v2.read" | "v2.keep" } | { kind: "mailbox.action" } | { kind: "mailbox.handle.set" }>): DaemonCommand {
  if (command.kind === "habit.probe") {
    return {
      kind: "habit.probe",
      agent: command.agent,
      habitName: command.habitName,
      noSend: true,
    }
  }
  if (command.kind === "habit.poke") return createSchedulerFireCommand(command) ?? command
  if (command.kind === "daemon.stop") return { kind: "daemon.stop" }
  if (command.kind === "mcp.call") return { ...command, turn: process.env.OURO_TURN }
  return command
}

function habitProbeJsonResponse(response: DaemonResponse): string {
  const data = response.data && typeof response.data === "object" && !Array.isArray(response.data)
    ? response.data as Record<string, unknown>
    : null
  const status = typeof data?.status === "string" ? data.status : "degraded"
  if (
    response.ok
    && data?.noSend === true
    && typeof data.transportInvocationCount === "number"
    && data.transportInvocationCount === 0
  ) {
    return JSON.stringify({
      noSend: true,
      status,
      transportInvocationCount: 0,
    }, null, 2)
  }
  return JSON.stringify({
    ok: false,
    noSend: true,
    status,
    transportInvocationCount: null,
    error: response.error
      ?? (!response.ok ? response.message : undefined)
      ?? "habit probe did not produce verified zero-transport evidence",
  }, null, 2)
}

// ── Hatch input resolution ──

interface HatchAnswers {
  agentName?: string
  humanName?: string
  provider?: string
  credentials?: HatchCredentialsInput
  /** Whether the file holds an answer only `ouro-v2 hatch` understands. */
  forOuroV2?: boolean
}

const HATCH_ANSWERS = ["agentName", "humanName", "provider", "credentials"]
/** The answers only `ouro-v2 hatch` understands: ANSWERS in engine/crates/ouro-cli/src/hatch.rs, less the four both read. */
const OURO_V2_ANSWERS = ["helpWith", "manner", "computer", "model", "talk"]

/** An answers file for an unattended hatch: JSON with agentName, humanName, provider and credentials, or everything `ouro-v2 hatch` asks. */
function readHatchAnswers(filePath: string): HatchAnswers {
  const raw = readSecretValueFile("--answers", filePath)
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    throw new Error(`--answers ${filePath} is not JSON. Expected {"agentName", "humanName", "provider", "credentials"}.`)
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error(`--answers ${filePath} must be a JSON object.`)
  const answers = parsed as Record<string, unknown>
  const text = (key: string): string | undefined => typeof answers[key] === "string" ? answers[key] as string : undefined
  const credentials = answers.credentials && typeof answers.credentials === "object" && !Array.isArray(answers.credentials)
    ? answers.credentials as HatchCredentialsInput
    : undefined
  const unknown = Object.keys(answers).filter((key) => ![...HATCH_ANSWERS, ...OURO_V2_ANSWERS].includes(key))
  if (unknown.length > 0) {
    throw hatchUsage(`${unknown.map((key) => `"${key}"`).join(", ")} in ${filePath} ${unknown.length === 1 ? "isn't an answer" : "aren't answers"} a new agent can be made from. Nothing was changed. Use only ${[...HATCH_ANSWERS, ...OURO_V2_ANSWERS].join(", ")}.`)
  }
  const forOuroV2 = OURO_V2_ANSWERS.some((key) => key in answers)
  return { agentName: text("agentName"), humanName: text("humanName"), provider: text("provider"), credentials, forOuroV2 }
}

async function resolveHatchInput(command: Extract<OuroCliCommand, { kind: "hatch.start" }>, answers: HatchAnswers, deps: OuroCliDeps): Promise<import("../hatch/hatch-flow").HatchFlowInput> {
  // An unattended hatch never prompts: whatever the answers and flags leave out is a usage error.
  const prompt = command.answersFile ? undefined : deps.promptInput
  const agentName = command.agentName ?? answers.agentName ?? (prompt ? await prompt("Hatchling name: ") : "")
  const humanName = command.humanName ?? answers.humanName ?? (prompt ? await prompt("Your name: ") : os.userInfo().username)
  const providerRaw = command.provider ?? answers.provider ?? (prompt ? await prompt("Provider (azure|anthropic|minimax|openai-codex|github-copilot): ") : "")

  if (!agentName || !humanName || !isAgentProvider(providerRaw)) {
    throw new Error(`Usage\n${usage()}`)
  }

  const progress = createHumanCommandProgress(deps, "hatch auth")
  let credentials: Awaited<ReturnType<typeof resolveHatchCredentials>>
  try {
    progress.startPhase(`resolving ${providerRaw} credentials`)
    credentials = await resolveHatchCredentials({
      agentName,
      provider: providerRaw,
      credentials: command.credentials ?? answers.credentials,
      promptInput: prompt,
      runAuthFlow: deps.runAuthFlow,
      onProgress: (message) => progress.updateDetail(message),
    })
    progress.completePhase(`resolving ${providerRaw} credentials`, "ready")
  } catch (error) {
    progress.end()
    throw error
  }
  progress.end()

  const vaultUnlockSecret = command.secretFile
    ? await promptConfirmedVaultUnlockSecret({
      promptSecret: ensureVaultSecretPrompt(undefined, "create", command.secretFile),
      question: "",
      confirmQuestion: "",
      emptyError: `--secret-file ${command.secretFile} is empty.`,
    })
    : undefined

  return {
    agentName,
    humanName,
    provider: providerRaw,
    credentials,
    migrationPath: command.migrationPath,
    ...(vaultUnlockSecret ? { vaultUnlockSecret } : {}),
  }
}

// ── Hatch on ouro-v2 ──

/**
 * Whether a new agent belongs on ouro-v2: v1's daemon runs no agent here (by the rule `ouro up` follows), or there are no
 * agents yet. With `install`, ouro-v2 is there afterwards. A new computer gets v1 for a provider only v1 has.
 */
async function hatchesOnV2(deps: OuroCliDeps, install = true, provider?: string): Promise<boolean> {
  // The switch keeps a test that gives no stand-in away from the agents of the machine that runs it.
  if (!deps.findOuroV2 && (globalThis as Record<symbol, unknown>)[Symbol.for("ouro.test.noRealOuroV2")]) return false
  const bundlesRoot = (await import("./v2-lifecycle")).bundlesRootOf(deps)
  const v2Only = agentsOnV2OnlyMachine(bundlesRoot).length > 0
  if (!v2Only && anyAgentIn(bundlesRoot)) return false
  /* v8 ignore next -- production default: tests stand in for the installed program @preserve */
  if ((deps.findOuroV2 ?? findOuroV2Binary)()) return true
  const onlyV1 = !v2Only && provider !== undefined && !(V2_PROVIDERS as readonly string[]).includes(provider.trim())
  if (!onlyV1 && (install ? await getOuroV2("no agent was made", deps) : deps.installOuroV2)) return true
  if (!v2Only) return false
  throw Object.assign(new Error([
    "The agents on this machine run on ouro-v2, and ouro-v2 isn't on this terminal's PATH or in ~/.local/bin, so a new agent can't be hatched. Nothing was changed.",
    `${howToGetOuroV2()}\nIf it is installed somewhere else, add its folder to PATH. Then run this again.`,
  ].join("\n")), { code: "v2-missing" })
}

function hatchUsage(message: string): Error {
  return Object.assign(new Error(message), { code: "usage" })
}

/** The example is one line a person or a script can copy. */
const hatchAnswersHelp = (deps: OuroCliDeps): string => `${ouroCommand(deps)} hatch --answers <path>, where the file holds {"agentName": "Ada", "humanName": "Sam", "provider": "anthropic", "credentials": {"apiKey": "..."}}`

/**
 * Hands a file with answers only ouro-v2 understands to `ouro-v2 hatch`, whichever engine the other agents here run on.
 * ouro-v2 checks the answers, makes the agent, starts it and says how it went.
 */
async function handHatchToOuroV2(command: Extract<OuroCliCommand, { kind: "hatch.start" }>, answers: HatchAnswers, deps: OuroCliDeps): Promise<string> {
  const file = command.answersFile!
  const beside = ([["--agent", command.agentName], ["--human", command.humanName], ["--provider", command.provider], ["a credential", command.credentials], ["--secret-file", command.secretFile], ["--migration-path", command.migrationPath]] as const)
    .filter(([, given]) => given !== undefined).map(([flag]) => flag)
  if (beside.length > 0) {
    const vault = command.secretFile ? ` For a vault, run ${ouroCommand(deps)} vault create --agent <name> --secret-file <path> once the agent is made.` : ""
    throw hatchUsage(`${file} has answers for ouro-v2, which takes every answer from the file, so ${beside.join(", ")} can't go beside it. Nothing was changed. Put the answers in the file and run ${ouroCommand(deps)} hatch --answers ${shellArg(file)}.${vault}`)
  }
  // ouro-v2 opens the file itself. It can't when the answers came through a pipe, which reading them emptied, or through /dev/fd/3, which only this process has.
  if (!fs.statSync(file).isFile() || /^\/(?:dev\/(?:fd|stdin)|proc)(?:\/|$)/.test(path.resolve(file))) {
    throw hatchUsage(`The answers in ${file} are for ouro-v2, which reads them from an ordinary file. Nothing was changed. Save them in a file only you can read, run ${ouroCommand(deps)} hatch --answers <path>, and delete it once the agent is made.`)
  }
  // ouro-v2 says itself what is wrong with a missing provider or one it doesn't have.
  const provider = answers.provider?.trim() as AgentProvider | undefined
  const takes = provider === "github-copilot" ? ["githubToken", "baseUrl"] : provider && V2_API_KEYS[provider] ? ["apiKey"] : null
  const unused = takes ? Object.keys(answers.credentials ?? {}).filter((key) => !takes.includes(key)) : []
  if (unused.length > 0) {
    throw hatchUsage(`ouro-v2 can't use ${unused.map((key) => `"${key}"`).join(", ")} in the credentials of ${file}. Nothing was changed. Give ${takes![0]} for ${provider} and leave out the rest, then run this again.`)
  }
  const args = ["hatch", "--answers", file]
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const askHelp = () => (deps.captureV2Command ?? captureV2Command)(["help", "--json"])
  let help = await askHelp()
  if (!help && await getOuroV2("no agent was made", deps)) help = await askHelp()
  if (help?.exitCode === 0 && !help.stdout.includes('"hatch"')) {
    throw Object.assign(new Error(`${file} has answers for ouro-v2, and the ouro-v2 here is too old to make an agent from them. Nothing was changed. Run ${ouroCommand(deps)} update, then run this again.`), { code: "v2-too-old" })
  }
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = help && await (deps.runV2Command ?? runV2Command)("hatch", args, { aboutAgent: answers.agentName ?? "" })
  if (exitCode === null) throw v2Missing(`${file} has answers for ouro-v2`, "no agent was made. Nothing was changed")
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return ""
}

/** Who to hatch on ouro-v2 and with which credential, all of it settled before anything is written. */
async function resolveHatchOnV2(command: Extract<OuroCliCommand, { kind: "hatch.start" }>, answers: HatchAnswers, deps: OuroCliDeps): Promise<import("../hatch/hatch-flow").HatchFlowInput> {
  const { askForProvider, askUntil } = await import("./hatch-prompts")
  const ask = !command.answersFile && deps.promptInput && canAskPerson(deps)
    ? async (question: string): Promise<string> => (await deps.promptInput!(question)).trim()
    : undefined
  const needed = (value: string | undefined, missing: string): string => {
    const found = value?.trim()
    if (!found) throw hatchUsage(`${missing} Nothing was changed. Add it, or put every answer in a file: ${hatchAnswersHelp(deps)}`)
    return found
  }
  const nameProblem = (name: string): string | null => {
    if (!/^[A-Za-z0-9][A-Za-z0-9 _-]*$/.test(name)) return `"${name}" can't be an agent's name: use letters, numbers, spaces, - and _.`
    return fs.existsSync(agentBundleRoot(name, deps)) ? `There is already an agent in ${agentBundleRoot(name, deps)}.` : null
  }
  const namedAlready = (command.agentName ?? answers.agentName)?.trim()
  const agentName = namedAlready || !ask
    ? needed(namedAlready, "The new agent needs a name (--agent, or agentName in the answers file).")
    : await askUntil(ask, deps.writeStdout, "Hatchling name: ", nameProblem)
  if (!agentName) throw hatchUsage("No agent was made. Nothing was changed.")
  if (!/^[A-Za-z0-9][A-Za-z0-9 _-]*$/.test(agentName)) throw hatchUsage(`${nameProblem(agentName)} Nothing was changed.`)
  if (fs.existsSync(agentBundleRoot(agentName, deps))) {
    throw Object.assign(new Error(`There is already an agent in ${agentBundleRoot(agentName, deps)}. Nothing was changed. Hatch the new one under another name, or start this one: ${ouroCommand(deps)} up --agent ${shellArg(agentName)}`), { code: "bundle-exists" })
  }
  const humanName = (command.humanName ?? answers.humanName)?.trim() || await ask?.("Your name: ") || os.userInfo().username
  const wanted = (command.provider ?? answers.provider)?.trim() || undefined
  if (!wanted && !ask) throw hatchUsage(`The new agent needs a provider (--provider, or provider in the answers file): ${V2_PROVIDERS.join(", ")}. Nothing was changed. Add it, or put every answer in a file: ${hatchAnswersHelp(deps)}`)
  const provider = wanted ?? await askForProvider(ask!, deps.writeStdout, V2_PROVIDERS)
  if (!provider) throw hatchUsage("No agent was made. Nothing was changed.")
  if (!isAgentProvider(provider) || !V2_PROVIDERS.includes(provider)) {
    throw Object.assign(new Error(`${agentName} will run on ouro-v2, which has no ${provider} provider. Pick one of: ${V2_PROVIDERS.join(", ")}. Nothing was changed.`), { code: "provider-not-on-v2" })
  }

  const words = { who: `${agentName} will run on ouro-v2`, withKey: hatchAnswersHelp(deps) }
  const vaultUnlockSecret = command.secretFile
    ? await promptConfirmedVaultUnlockSecret({
      promptSecret: ensureVaultSecretPrompt(undefined, "create", command.secretFile),
      question: "",
      confirmQuestion: "",
      emptyError: `--secret-file ${command.secretFile} is empty.`,
    })
    : undefined
  const given = command.credentials ?? answers.credentials
  let credentials: HatchCredentialsInput
  if (given) {
    credentials = await checkHatchCredentialsForV2(provider, given, words, deps)
  } else if (command.answersFile) {
    throw hatchUsage(`The answers file has no credentials for ${provider}. Nothing was changed. Add ${V2_API_KEYS[provider] ? `"credentials": {"apiKey": "..."}` : `"credentials": {"githubToken": "..."}`}.`)
  } else {
    const asking = V2_API_KEYS[provider] && ask && deps.promptSecret
      ? { ...deps, promptSecret: async (question: string) => {
        const key = await askUntil(deps.promptSecret!, deps.writeStdout, question, (typed) => {
          if (!typed) return "No key was typed."
          return isClaudeSignIn(provider, typed) ? "That is a Claude sign-in token, and this needs an API key from console.anthropic.com." : null
        })
        if (key === null) throw hatchUsage("No agent was made. Nothing was changed.")
        return key
      } }
      : deps
    credentials = await askV2Credential(agentName, provider, words, asking)
  }
  return { agentName, humanName, provider, credentials, engine: "v2", ...(vaultUnlockSecret ? { vaultUnlockSecret } : {}) }
}

/** The credential given in flags or an answers file, once it is one ouro-v2 can use. */
async function checkHatchCredentialsForV2(provider: AgentProvider, given: HatchCredentialsInput, words: V2CredentialWords, deps: OuroCliDeps): Promise<HatchCredentialsInput> {
  const takes = V2_API_KEYS[provider] ? ["apiKey"] : ["githubToken", "baseUrl"]
  const flag = (field: string): string => ({ apiKey: "--api-key", githubToken: "--github-token", oauthAccessToken: "--oauth-token" })[field] ?? `--${field.replace(/[A-Z]/g, (letter) => `-${letter.toLowerCase()}`)}`
  const fields = Object.entries(given).filter(([, value]) => value?.trim()).map(([field]) => field)
  const extra = fields.filter((field) => !takes.includes(field))
  if (extra.length > 0 || !fields.includes(takes[0]!)) {
    throw hatchUsage([
      `${words.who}, which uses ${takes[0]} (${flag(takes[0]!)}) for ${provider}`,
      extra.length > 0 ? ` and can't use ${extra.map((field) => `${field} (${flag(field)})`).join(", ")}` : "",
      `. Nothing was changed. Run: ${words.withKey.replace(/"provider": "anthropic", "credentials": \{"apiKey"/, `"provider": "${provider}", "credentials": {"${takes[0]}"`)}`,
    ].join(""))
  }
  if (V2_API_KEYS[provider]) {
    const apiKey = given.apiKey!.trim()
    refuseClaudeSignIn(provider, apiKey, words)
    return { apiKey }
  }
  /* v8 ignore next -- production default: tests stand in for GitHub @preserve */
  const discover = deps.discoverCopilotBaseUrl ?? (async (token: string) => (await import("../auth/auth-flow")).discoverGithubCopilotBaseUrl(token))
  return { githubToken: given.githubToken, baseUrl: given.baseUrl ?? await discover(given.githubToken!) }
}

/** Has ouro-v2 keep a new agent's credential. The agent exists by now, so a failure is said and leaves it to be finished. */
async function keepForHatchling(agent: string, provider: AgentProvider, credentials: HatchCredentialsInput, inVault: boolean, deps: OuroCliDeps): Promise<boolean> {
  try {
    return await keepOnV2(agent, provider, credentials, deps, inVault)
  } catch (error) {
    deps.writeStdout((error as Error).message)
    deps.setExitCode?.(1)
    return false
  }
}

/** `ouro` as the person's terminal can run it. */
function ouroCommand(deps: OuroCliDeps): string {
  return ouroHere({ homeDir: deps.homeDir })
}

/** Starts a new ouro-v2 agent and opens its chat, or says what to run. */
async function bringUpOnV2(agent: string, provider: AgentProvider, credentialKept: boolean, chat: boolean, deps: OuroCliDeps): Promise<string> {
  const name = shellArg(agent)
  const ouro = ouroCommand(deps)
  if (!credentialKept) {
    const message = `${agent} is hatched in ${agentBundleRoot(agent, deps)}, but ouro-v2 has no credential for it yet, so it wasn't started. The reason is above. Once that is fixed: ${ouro} auth --agent ${name} --provider ${provider}, then ${ouro} up --agent ${name}`
    deps.writeStdout(message)
    return message
  }
  let started = true
  const progress = createHumanCommandProgress(deps, "up")
  const up = await startV2Agents(agent, { ...deps, setExitCode: (code) => { started = false; deps.setExitCode?.(code) } }, progress)
  progress.end()
  deps.writeStdout((await import("./hatch-prompts")).commandsHere(up!.text, ouro))
  if (!started) {
    const message = `${agent} is hatched in ${agentBundleRoot(agent, deps)}. To see what is wrong: ${ouro} doctor --agent ${name}`
    deps.writeStdout(message)
    return message
  }
  if (chat && deps.startChat && canAskPerson(deps)) {
    await openV2Chat(agent, deps)
    return ""
  }
  return writeCommandOutcome(deps, {
    title: "Hatch complete",
    subtitle: `${agent} just arrived.`,
    summary: `${agent} is running and ready for first contact.`,
    sections: [
      { title: "What changed", lines: [`Bundle: ${agentBundleRoot(agent, deps)}`] },
      { title: "Next moves", lines: [`Talk to them with ${ouro} chat ${name}.`, `Use ${ouro} connect --agent ${name} to bring more capabilities online.`] },
    ],
    fallbackLines: [
      `Hatched ${agent} in ${agentBundleRoot(agent, deps)}.`,
      `Talk to it: ${ouro} chat ${name}`,
      `Connect more to it: ${ouro} connect --agent ${name}`,
    ],
  })
}

/** Hatches an agent for ouro-v2 from flags, an answers file and questions. */
async function hatchOnV2(command: Extract<OuroCliCommand, { kind: "hatch.start" }>, answers: HatchAnswers, deps: OuroCliDeps): Promise<string> {
  const input = await resolveHatchOnV2(command, answers, deps)
  const { agentName, provider } = input
  await hatchesOnV2(deps)
  // The key can be read from the agent's vault instead.
  if (!input.vaultUnlockSecret) {
    const { refuseIfV2CannotKeepAKey } = await import("./v2-lifecycle")
    await refuseIfV2CannotKeepAKey(provider, deps)
  }
  const { vaultLocked } = await deps.runHatchFlow!(input)
  await performSystemSetup(deps)
  if (vaultLocked) {
    deps.writeStdout(`${agentName}'s vault was made, but this machine couldn't keep what opens it: ${vaultLocked}\nOnce that is fixed: ${ouroCommand(deps)} vault unlock --agent ${shellArg(agentName)}`)
    deps.setExitCode?.(1)
  }
  const kept = await keepForHatchling(agentName, provider, input.credentials, false, deps)
  if (kept && !input.vaultUnlockSecret) {
    deps.writeStdout(`${agentName}'s ${provider} credential is kept on this machine only. To give it a vault its other copies can use: ${ouroCommand(deps)} vault create --agent ${shellArg(agentName)}`)
  }
  return bringUpOnV2(agentName, provider, kept, !command.noChat, deps)
}

/** Has the guide hatch a new agent, then starts it where it runs and opens its chat. */
async function hatchWithGuide(deps: OuroCliDeps): Promise<string> {
  const onV2 = await hatchesOnV2(deps, canAskPerson(deps))
  if (onV2 && !canAskPerson(deps)) {
    throw needsTerminal(`Hatching an agent asks questions, and there is no terminal to ask them in. Nothing was changed. Run ${ouroCommand(deps)} hatch in a terminal, or answer in a file: ${hatchAnswersHelp(deps)}`)
  }
  // Where the person chose a plaintext unlock, the key can come from the vault though this machine can't keep one.
  if (onV2 && process.env.OURO_VAULT_UNLOCK_STORE?.trim() !== "plaintext-file") {
    const { refuseIfV2CannotKeepAKey } = await import("./v2-lifecycle")
    await refuseIfV2CannotKeepAKey("anthropic", deps)
  }
  // System setup first — ouro command, subagents, UTI — before the interactive specialist
  await performSystemSetup(deps)
  if (onV2) {
    let kept = false
    let using: AgentProvider = "anthropic"
    const hatched = await deps.runSerpentGuide!({
      // The guide's last step saved it in the new agent's vault.
      keep: async (agent, provider, credentials) => {
        using = provider
        kept = await keepForHatchling(agent, provider, credentials, true, deps)
      },
    })
    return hatched ? bringUpOnV2(hatched, using, kept, true, deps) : ""
  }
  const hatchlingName = await deps.runSerpentGuide!()
  if (!hatchlingName) return ""
  await ensureDaemonRunning(deps)
  if (deps.startChat) await deps.startChat(hatchlingName)
  return ""
}

// ── Provider selection CLI helpers ──

export function providerCliHomeDir(deps: OuroCliDeps): string {
  return providerCredentialMachineHomeDir(deps.homeDir)
}

function providerCliAgentRoot(command: { agent: string }, deps: OuroCliDeps): string {
  return agentBundleRoot(command.agent, deps)
}

function providerCliNow(deps: OuroCliDeps): Date {
  return new Date((deps.now ?? Date.now)())
}

export function readAgentSyncConfigForCliMutation(agent: string, deps: OuroCliDeps): SyncConfig {
  try {
    const configPath = path.join(providerCliAgentRoot({ agent }, deps), "agent.json")
    const parsed = JSON.parse(fs.readFileSync(configPath, "utf-8")) as { sync?: { enabled?: unknown; remote?: unknown; branch?: unknown } }
    return {
      enabled: parsed.sync?.enabled === true,
      remote: typeof parsed.sync?.remote === "string" && parsed.sync.remote.trim() ? parsed.sync.remote : "origin",
      branch: typeof parsed.sync?.branch === "string" && parsed.sync.branch.trim() ? parsed.sync.branch : "main",
    }
  } catch {
    /* v8 ignore next -- defensive: post-mutation sync should not break an already-successful CLI repair if agent.json becomes unreadable @preserve */
    return { enabled: false, remote: "origin", branch: "main" }
  }
}

/** How long a CLI command waits for the bundle sync lock before reporting busy. */
export const CLI_SYNC_LOCK_WAIT_MS = 60_000

/**
 * Sync the bundle after a CLI change and report what actually happened. The
 * sync is awaited: a one-shot CLI that exits explicitly would otherwise kill a
 * push it had already reported.
 */
async function pushAgentBundleAfterCliMutation(agent: string, deps: OuroCliDeps): Promise<string | null> {
  const sync = readAgentSyncConfigForCliMutation(agent, deps)
  if (!sync.enabled) return null

  const agentRoot = providerCliAgentRoot({ agent }, deps)
  const result = await syncNow(agentRoot, sync, agent, deps.syncLockWaitMs ?? CLI_SYNC_LOCK_WAIT_MS)
  if (result.paused) return `bundle sync: paused until ${result.pausedUntil}; nothing pushed`
  if (result.ok) {
    return `bundle sync: ran post-change sync (remote: ${sync.remote})`
  }
  return `bundle sync: could not push bundle changes (${result.error})`
}

function bundleHasRemote(agentRoot: string, remote: string): boolean {
  try {
    return execFileSync("git", ["remote"], { cwd: agentRoot, stdio: "pipe" }).toString().split("\n").map((line) => line.trim()).includes(remote)
  } catch {
    /* v8 ignore next -- syncNow just ran git in this bundle; this only words the success line @preserve */
    return false
  }
}

/** `ouro sync`: one fetch, merge and push, reported as it happened. Exits 1 unless the bundle synced. */
async function executeSync(agent: string, deps: OuroCliDeps): Promise<string> {
  const sync = readAgentSyncConfigForCliMutation(agent, deps)
  if (!sync.enabled) return returnCliFailure(deps, `sync is off for ${agent}: agent.json has no "sync": { "enabled": true }`)
  const agentRoot = providerCliAgentRoot({ agent }, deps)
  const result = await syncNow(agentRoot, sync, agent, deps.syncLockWaitMs ?? CLI_SYNC_LOCK_WAIT_MS)
  if (result.paused) return returnCliFailure(deps, `sync paused until ${result.pausedUntil}`)
  if (result.busy) {
    return returnCliFailure(deps, `sync busy: another sync holds the lock${result.holderPid == null ? "" : ` (pid ${result.holderPid})`}`)
  }
  if (!result.ok) return returnCliFailure(deps, `sync failed for ${agent}: ${result.error}`)
  const message = bundleHasRemote(agentRoot, sync.remote)
    ? `synced ${agent}: up to date with ${sync.remote}/${sync.branch}`
    : `synced ${agent}: committed locally; no remote "${sync.remote}"`
  deps.writeStdout(message)
  return message
}

function writeAgentVaultConfig(
  agentName: string,
  configPath: string,
  config: AgentConfig,
  vault: { email: string; serverUrl: string },
): void {
  const nextConfig = {
    ...config,
    vault: {
      ...config.vault,
      email: vault.email,
      serverUrl: vault.serverUrl,
    },
  }
  writeAgentConfigFile(configPath, nextConfig)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.vault_config_written",
    message: "wrote credential vault locator to agent config",
    meta: { agentName, configPath, email: vault.email, serverUrl: vault.serverUrl },
  })
}

type JsonRecord = Record<string, unknown>

interface VaultRecoverSourceImport {
  sourcePath: string
  providers: Array<{
    provider: AgentProvider
    credentials: Record<string, string | number>
    config: Record<string, string | number>
  }>
  runtimeConfig: RuntimeCredentialConfig
}

function isJsonRecord(value: unknown): value is JsonRecord {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function daemonMessageReceiptId(response: DaemonResponse): string | undefined {
  if (!isJsonRecord(response.data)) return undefined
  const id = response.data.id
  return typeof id === "string" && id.trim().length > 0 ? id : undefined
}

function cloneJsonRecord(value: JsonRecord): JsonRecord {
  return JSON.parse(JSON.stringify(value)) as JsonRecord
}

function importableCredentialFields(value: unknown): Record<string, string | number> {
  if (!isJsonRecord(value)) return {}
  const result: Record<string, string | number> = {}
  for (const [key, fieldValue] of Object.entries(value)) {
    if (typeof fieldValue === "string" && fieldValue.trim()) {
      result[key] = fieldValue
    } else if (typeof fieldValue === "number" && Number.isFinite(fieldValue)) {
      result[key] = fieldValue
    }
  }
  return result
}

function providerImportFromRaw(
  provider: AgentProvider,
  raw: unknown,
): { provider: AgentProvider; credentials: Record<string, string | number>; config: Record<string, string | number> } | null {
  if (!isJsonRecord(raw)) return null
  const hasStructuredFields = isJsonRecord(raw.credentials) || isJsonRecord(raw.config)
  const fields = hasStructuredFields
    ? {
      credentials: importableCredentialFields(raw.credentials),
      config: importableCredentialFields(raw.config),
    }
    : splitProviderCredentialFields(provider, raw)
  if (Object.keys(fields.credentials).length === 0 && Object.keys(fields.config).length === 0) return null
  return { provider, credentials: fields.credentials, config: fields.config }
}

function recoverProviderImports(raw: JsonRecord): VaultRecoverSourceImport["providers"] {
  const providers = isJsonRecord(raw.providers) ? raw.providers : raw
  const imports: VaultRecoverSourceImport["providers"] = []
  for (const [providerName, providerRaw] of Object.entries(providers)) {
    if (!isAgentProvider(providerName)) continue
    const imported = providerImportFromRaw(providerName, providerRaw)
    if (imported) imports.push(imported)
  }
  return imports
}

const RECOVER_RUNTIME_EXCLUDED_TOP_LEVEL = new Set(["providers", "vault", "context", "schemaVersion", "updatedAt"])
const MACHINE_RUNTIME_CONFIG_TOP_LEVEL = new Set(["bluebubbles", "bluebubblesChannel"])

function recoverRuntimeConfig(raw: JsonRecord): RuntimeCredentialConfig {
  const config: RuntimeCredentialConfig = {}
  for (const [key, value] of Object.entries(raw)) {
    if (RECOVER_RUNTIME_EXCLUDED_TOP_LEVEL.has(key) || isAgentProvider(key)) continue
    config[key] = isJsonRecord(value) ? cloneJsonRecord(value) : value
  }
  return config
}

function mergeRuntimeConfig(a: RuntimeCredentialConfig, b: RuntimeCredentialConfig): RuntimeCredentialConfig {
  const merged: RuntimeCredentialConfig = { ...a }
  for (const [key, value] of Object.entries(b)) {
    if (isJsonRecord(merged[key]) && isJsonRecord(value)) {
      merged[key] = mergeRuntimeConfig(merged[key] as RuntimeCredentialConfig, value as RuntimeCredentialConfig)
    } else {
      merged[key] = isJsonRecord(value) ? cloneJsonRecord(value) : value
    }
  }
  return merged
}

function splitRuntimeConfigByScope(config: RuntimeCredentialConfig): {
  agentConfig: RuntimeCredentialConfig
  machineConfig: RuntimeCredentialConfig
} {
  const agentConfig: RuntimeCredentialConfig = {}
  const machineConfig: RuntimeCredentialConfig = {}
  for (const [key, value] of Object.entries(config)) {
    const target = MACHINE_RUNTIME_CONFIG_TOP_LEVEL.has(key) ? machineConfig : agentConfig
    target[key] = isJsonRecord(value) ? cloneJsonRecord(value) : value
  }
  return { agentConfig, machineConfig }
}

function readVaultRecoverSource(sourcePath: string): VaultRecoverSourceImport {
  const resolved = path.resolve(sourcePath)
  let parsed: unknown
  try {
    parsed = JSON.parse(fs.readFileSync(resolved, "utf8")) as unknown
  } catch (error) {
    const reason = String(error)
    throw new Error(`cannot read vault recover source ${resolved}: ${reason}`)
  }
  if (!isJsonRecord(parsed)) {
    throw new Error(`vault recover source ${resolved} must be a JSON object`)
  }
  return {
    sourcePath: resolved,
    providers: recoverProviderImports(parsed),
    runtimeConfig: recoverRuntimeConfig(parsed),
  }
}

function isGeneratedRepairVaultEmail(email: string): boolean {
  const [local, domain] = email.trim().split("@")
  return domain?.toLowerCase() === "ouro.bot" && /\+(?:replaced|recovered)-\d{14}(?:$|\+)/i.test(local)
}

function defaultRepairVaultEmail(agentName: string, config: AgentConfig): string {
  const configuredEmail = config.vault?.email?.trim()
  if (configuredEmail && !isGeneratedRepairVaultEmail(configuredEmail)) return configuredEmail
  return defaultStableVaultEmail(agentName)
}

function ensureVaultSecretPrompt(
  promptSecret: OuroCliDeps["promptSecret"],
  action: "create" | "replace" | "recover" | "unlock",
  secretFile?: string,
): (question: string) => Promise<string> {
  if (secretFile) {
    // Read once: /dev/stdin can only be read once, and a confirmation prompt asks again.
    const secret = readSecretValueFile("--secret-file", secretFile)
    return async () => secret
  }
  if (promptSecret) return promptSecret
  throw needsTerminal(`vault ${action} requires an interactive secret prompt that does not echo the vault unlock secret`)
}

function rejectGeneratedVaultUnlockSecret(action: "create" | "replace" | "recover"): never {
  throw new Error(`vault ${action} no longer supports --generate-unlock-secret. Re-run without that flag and enter a human-chosen unlock secret; Ouro will not print vault unlock secrets.`)
}

/** Saves a vault's unlock secret. When that fails for a vault made a moment ago (`created`) the vault is still there, so making it again is the wrong next step. */
function saveVaultUnlockSecret(created: boolean, ...[config, secret, deps]: Parameters<typeof storeVaultUnlockSecret>): ReturnType<typeof storeVaultUnlockSecret> {
  try {
    return storeVaultUnlockSecret(config, secret, deps)
  } catch (error) {
    const { code, message } = error as { code?: string; message: string }
    const failed = new Error(created ? `The vault was created, but its unlock secret was not saved on this computer. Next, run \`ouro vault unlock --agent ${config.agentName}\` with the secret you just chose, not this command again. ${message}` : message)
    // The refusal the vault cards name keeps its code; anything else, such as a file error, is a failure without one.
    throw code === "keychain-refused" ? Object.assign(failed, { code }) : failed
  }
}

async function createRepairVaultForAgent(input: {
  action: "replace" | "recover"
  agentName: string
  email: string
  serverUrl: string
  unlockSecret: string
  store?: VaultUnlockStoreKind
  deps: OuroCliDeps
  progress: CommandProgress
  configPath: string
  config: AgentConfig
}): Promise<{ ok: true; store: ReturnType<typeof storeVaultUnlockSecret> } | { ok: false; message: string }> {
  resolveVaultUnlockStore({ agentName: input.agentName, email: input.email, serverUrl: input.serverUrl }, { homeDir: input.deps.homeDir, store: input.store })
  const result = await runCommandProgressPhase(
    input.progress,
    "creating vault account",
    () => createVaultAccount("Ouro credential vault", input.serverUrl, input.email, input.unlockSecret),
    (created) => created.success ? "created" : "failed",
  )
  if (!result.success) {
    const message = [
      `vault ${input.action} failed for ${input.agentName}: ${result.error}`,
      "",
      "Could not create the selected vault account.",
      "If this is the existing vault, run:",
      `  ouro vault unlock --agent ${input.agentName}`,
      "If the unlock secret is lost and you intentionally need a different vault account, rerun with --email <email>.",
      "If this looks like a server or network issue, check --server and retry.",
    ].join("\n")
    input.deps.writeStdout(message)
    return { ok: false, message }
  }

  const store = await runCommandProgressPhase(
    input.progress,
    "saving local unlock",
    () => {
      writeAgentVaultConfig(input.agentName, input.configPath, input.config, { email: input.email, serverUrl: input.serverUrl })
      return saveVaultUnlockSecret(true, {
        agentName: input.agentName,
        email: input.email,
        serverUrl: input.serverUrl,
      }, input.unlockSecret, { homeDir: input.deps.homeDir, store: input.store })
    },
    (saved) => saved.kind,
  )
  await runCommandProgressPhase(
    input.progress,
    "checking vault access",
    async () => {
      resetCredentialStore()
      await getCredentialStore(input.agentName).get("__ouro_vault_probe__")
    },
    () => "ok",
  )
  return { ok: true, store }
}

async function executeVaultUnlock(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.unlock" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide does not have a persistent credential vault. Hatch bootstrap uses selected provider credentials in memory only.")
  }
  const promptSecret = command.fromEscrow ? undefined : ensureVaultSecretPrompt(deps.promptSecret, "unlock", command.secretFile)
  const { config } = readAgentConfigForAgent(command.agent, deps.bundlesRoot)
  const vault = resolveVaultConfig(command.agent, config.vault)
  const unlockSecret = promptSecret
    ? await promptSecret(`${vaultUnlockSecretName({ agentName: command.agent, email: vault.email })}: `)
    : await readUnlockSecretFromEscrow(command.agent, command.fromEscrow!, deps)
  const progress = createHumanCommandProgress(deps, "vault unlock")
  let store: ReturnType<typeof storeVaultUnlockSecret> | undefined
  try {
    await runCommandProgressPhase(
      progress,
      "checking vault access",
      (report) => probeCredentialVaultAccess(command.agent, unlockSecret, { homeDir: deps.homeDir, onProgress: report }),
      () => "ok",
    )
    store = await runCommandProgressPhase(
      progress,
      "saving local unlock",
      () => saveVaultUnlockSecret(false, {
        agentName: command.agent,
        email: vault.email,
        serverUrl: vault.serverUrl,
      }, unlockSecret, { homeDir: deps.homeDir, store: command.store }),
      (saved) => saved.kind,
    )
    resetCredentialStore()
  } finally {
    progress.end()
  }
  const escrowLine = await resealEscrowAfterUnlockChange(command.agent, deps)
  const fromLine = command.fromEscrow ? [`unlock secret taken back from the copy ${command.fromEscrow} holds`] : []
  const fallbackLines = [
    `vault unlocked for ${command.agent} on this machine`,
    `vault: ${vault.email} at ${vault.serverUrl}`,
    formatLocalUnlockStoreLine(store),
    ...fromLine,
    ...(escrowLine ? [escrowLine] : []),
  ]
  return writeCommandOutcome(deps, {
    title: "Credential vault",
    subtitle: `${command.agent}'s vault is open on this machine again.`,
    summary: `This machine can now open ${command.agent}'s vault without re-entering the unlock secret every request.`,
    sections: [
      {
        title: "What changed",
        lines: [
          `Vault: ${vault.email} at ${vault.serverUrl}`,
          formatLocalUnlockStoreLine(store),
          ...fromLine,
          ...(escrowLine ? [escrowLine] : []),
          "secret was not printed",
        ],
      },
      {
        title: "Next moves",
        lines: [
          `Run ${startCommand(command.agent, deps)} so Ouro can check ${command.agent} again.`,
          `If credentials are still missing, run ouro auth --agent ${command.agent} --provider <provider>.`,
        ],
      },
    ],
    fallbackLines,
  })
}

async function executeVaultCreate(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.create" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide does not have a persistent credential vault. Create a vault for the hatchling agent, not SerpentGuide.")
  }
  if (command.generateUnlockSecret) rejectGeneratedVaultUnlockSecret("create")
  const { configPath, config } = readAgentConfigForAgent(command.agent, deps.bundlesRoot)
  const configuredVault = resolveVaultConfig(command.agent, config.vault)
  const email = command.email ?? config.vault?.email ?? configuredVault.email
  const promptSecret = ensureVaultSecretPrompt(deps.promptSecret, "create", command.secretFile)
  const serverUrl = command.serverUrl ?? config.vault?.serverUrl ?? configuredVault.serverUrl
  // Fail before creating the account when this machine has nowhere to keep the unlock secret.
  resolveVaultUnlockStore({ agentName: command.agent, email, serverUrl }, { homeDir: deps.homeDir, store: command.store })
  const unlockSecret = await promptConfirmedVaultUnlockSecret({
    promptSecret,
    question: `Choose ${vaultUnlockSecretName({ agentName: command.agent, email })}: `,
    confirmQuestion: `Confirm ${vaultUnlockSecretName({ agentName: command.agent, email })}: `,
    emptyError: "vault create requires an unlock secret. Re-run in an interactive terminal and enter a human-chosen unlock secret.",
  })
  const progress = createHumanCommandProgress(deps, "vault create")
  let store: ReturnType<typeof storeVaultUnlockSecret> | undefined
  try {
    await runCommandProgressPhase(
      progress,
      "creating vault account",
      async () => {
        const result = await createVaultAccount("Ouro credential vault", serverUrl, email, unlockSecret)
        if (!result.success) {
          throw new Error([
            `vault create failed for ${command.agent}: ${result.error}`,
            "",
            "If this vault account already exists, run:",
            `  ouro vault unlock --agent ${command.agent}`,
          ].join("\n"))
        }
      },
      () => "created",
    )
    store = await runCommandProgressPhase(
      progress,
      "saving local unlock",
      () => {
        writeAgentVaultConfig(command.agent, configPath, config, { email, serverUrl })
        return saveVaultUnlockSecret(true, {
          agentName: command.agent,
          email,
          serverUrl,
        }, unlockSecret, { homeDir: deps.homeDir, store: command.store })
      },
      (saved) => saved.kind,
    )
    await runCommandProgressPhase(
      progress,
      "checking vault access",
      async () => {
        resetCredentialStore()
        await getCredentialStore(command.agent).get("__ouro_vault_probe__")
      },
      () => "ok",
    )
  } finally {
    progress.end()
  }
  /* v8 ignore next -- defensive: success path assigns store before continuing @preserve */
  if (!store) throw new Error(`vault create failed for ${command.agent}: local unlock material was not saved`)
  const escrowLine = await resealEscrowAfterUnlockChange(command.agent, deps)
  const syncSummary = await pushAgentBundleAfterCliMutation(command.agent, deps)
  const fallbackLines = [
    `vault created for ${command.agent}`,
    `vault: ${email} at ${serverUrl}`,
    formatLocalUnlockStoreLine(store),
    "All raw credentials for this agent will be stored in this Ouro credential vault.",
    "Keep the vault unlock secret saved outside Ouro. Another machine will need it once.",
    ...(escrowLine ? [escrowLine] : []),
    ...(syncSummary ? [syncSummary] : []),
  ]
  return writeCommandOutcome(deps, {
    title: "Credential vault",
    subtitle: `${command.agent}'s credential vault is ready.`,
    summary: `All raw credentials for ${command.agent} now live in this vault.`,
    sections: [
      {
        title: "What changed",
        lines: [
          `Vault: ${email} at ${serverUrl}`,
          formatLocalUnlockStoreLine(store),
          "This vault will hold provider and runtime credentials for the agent.",
          ...(escrowLine ? [escrowLine] : []),
          "secret was not printed",
          ...(syncSummary ? [syncSummary] : []),
        ],
      },
      {
        title: "Next moves",
        lines: [
          `Authenticate the providers ${command.agent} should use with ouro auth --agent ${command.agent} --provider <provider>.`,
          `Then run ${startCommand(command.agent, deps)} so Ouro can bring ${command.agent} online.`,
        ],
      },
    ],
    fallbackLines,
  })
}

async function executeVaultReplace(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.replace" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide does not have a persistent credential vault. Replace the hatchling agent vault, not SerpentGuide.")
  }
  if (command.generateUnlockSecret) rejectGeneratedVaultUnlockSecret("replace")
  const promptSecret = ensureVaultSecretPrompt(deps.promptSecret, "replace", command.secretFile)
  const { configPath, config } = readAgentConfigForAgent(command.agent, deps.bundlesRoot)
  const configuredVault = resolveVaultConfig(command.agent, config.vault)
  const email = command.email ?? defaultRepairVaultEmail(command.agent, config)
  const serverUrl = command.serverUrl ?? config.vault?.serverUrl ?? configuredVault.serverUrl
  const unlockSecret = await promptConfirmedVaultUnlockSecret({
    promptSecret,
    question: `Choose a new value for ${vaultUnlockSecretName({ agentName: command.agent, email })}: `,
    confirmQuestion: `Confirm the new value for ${vaultUnlockSecretName({ agentName: command.agent, email })}: `,
    emptyError: "vault replace requires an unlock secret. Re-run in an interactive terminal and enter a human-chosen unlock secret.",
  })

  const progress = createHumanCommandProgress(deps, "vault replace")
  let repair: Awaited<ReturnType<typeof createRepairVaultForAgent>> | undefined
  try {
    repair = await createRepairVaultForAgent({
      action: "replace",
      agentName: command.agent,
      email,
      serverUrl,
      unlockSecret,
      store: command.store,
      deps,
      progress,
      configPath,
      config,
    })
  } finally {
    progress.end()
  }
  /* v8 ignore next -- defensive: createRepairVaultForAgent either returns or throws @preserve */
  if (!repair) throw new Error(`vault replace failed for ${command.agent}: no vault repair result`)
  if (!repair.ok) return repair.message
  const escrowLine = await resealEscrowAfterUnlockChange(command.agent, deps)
  const syncSummary = await pushAgentBundleAfterCliMutation(command.agent, deps)
  const fallbackLines = [
    `vault replaced for ${command.agent}`,
    `vault: ${email} at ${serverUrl}`,
    formatLocalUnlockStoreLine(repair.store),
    "imported: none",
    `next: ouro repair --agent ${command.agent}`,
    "Keep the vault unlock secret saved outside Ouro. Another machine will need it once.",
    ...(escrowLine ? [escrowLine] : []),
    ...(syncSummary ? [syncSummary] : []),
  ]
  return writeCommandOutcome(deps, {
    title: "Credential vault",
    subtitle: `${command.agent} has a fresh vault.`,
    summary: `${command.agent} now has a fresh empty vault.`,
    sections: [
      {
        title: "What changed",
        lines: [
          `Vault: ${email} at ${serverUrl}`,
          formatLocalUnlockStoreLine(repair.store),
          "Imported: none",
          ...(escrowLine ? [escrowLine] : []),
          "secret was not printed",
          ...(syncSummary ? [syncSummary] : []),
        ],
      },
      {
        title: "Next moves",
        lines: [
          `Re-enter provider credentials with ouro auth --agent ${command.agent} --provider <provider>.`,
          `Re-enter runtime secrets with ouro connect --agent ${command.agent} or ouro vault config set --agent ${command.agent} --key <field>.${runsOnV2(command.agent, deps) ? ` Only ${RUNTIME_CONFIG_READERS} need them.` : ""}`,
          `Then run ouro repair --agent ${command.agent} or ${startCommand(command.agent, deps)}.`,
        ],
      },
    ],
    fallbackLines,
  })
}

async function executeVaultRecover(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.recover" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide does not have a persistent credential vault. Recover the hatchling agent vault, not SerpentGuide.")
  }
  if (command.generateUnlockSecret) rejectGeneratedVaultUnlockSecret("recover")
  const sourceImports = command.sources.map(readVaultRecoverSource)
  const promptSecret = ensureVaultSecretPrompt(deps.promptSecret, "recover", command.secretFile)
  const now = providerCliNow(deps)
  const { configPath, config } = readAgentConfigForAgent(command.agent, deps.bundlesRoot)
  const configuredVault = resolveVaultConfig(command.agent, config.vault)
  const email = command.email ?? defaultRepairVaultEmail(command.agent, config)
  const serverUrl = command.serverUrl ?? config.vault?.serverUrl ?? configuredVault.serverUrl
  const unlockSecret = await promptConfirmedVaultUnlockSecret({
    promptSecret,
    question: `Choose a new value for ${vaultUnlockSecretName({ agentName: command.agent, email })}: `,
    confirmQuestion: `Confirm the new value for ${vaultUnlockSecretName({ agentName: command.agent, email })}: `,
    emptyError: "vault recover requires an unlock secret. Re-run in an interactive terminal and enter a human-chosen unlock secret.",
  })

  const progress = createHumanCommandProgress(deps, "vault recover")
  let repair: Awaited<ReturnType<typeof createRepairVaultForAgent>> | undefined
  const importedProviders = new Set<AgentProvider>()
  let runtimeFields: string[] = []
  let machineRuntimeFields: string[] = []
  try {
    repair = await createRepairVaultForAgent({
      action: "recover",
      agentName: command.agent,
      email,
      serverUrl,
      unlockSecret,
      store: command.store,
      deps,
      progress,
      configPath,
      config,
    })
    if (!repair.ok) return repair.message

    await runCommandProgressPhase(
      progress,
      "importing recovered credentials",
      async () => {
        let mergedRecoveredRuntimeConfig: RuntimeCredentialConfig = {}
        for (const source of sourceImports) {
          for (const provider of source.providers) {
            await upsertProviderCredential({
              agentName: command.agent,
              provider: provider.provider,
              credentials: provider.credentials,
              config: provider.config,
              provenance: { source: "manual" },
              now,
            })
            importedProviders.add(provider.provider)
          }
          mergedRecoveredRuntimeConfig = mergeRuntimeConfig(mergedRecoveredRuntimeConfig, source.runtimeConfig)
        }

        const splitRuntimeConfig = splitRuntimeConfigByScope(mergedRecoveredRuntimeConfig)
        runtimeFields = summarizeRuntimeConfigFields(splitRuntimeConfig.agentConfig)
        machineRuntimeFields = summarizeRuntimeConfigFields(splitRuntimeConfig.machineConfig)
        if (runtimeFields.length > 0) {
          await upsertRuntimeCredentialConfig(command.agent, splitRuntimeConfig.agentConfig, now)
        }
        if (machineRuntimeFields.length > 0) {
          await mergeMachineRuntimeCredentialConfig(command.agent, currentMachineId(deps), splitRuntimeConfig.machineConfig, now)
        }
        return {
          providerCount: importedProviders.size,
          runtimeCount: runtimeFields.length,
          machineRuntimeCount: machineRuntimeFields.length,
        }
      },
      (imported) => `${imported.providerCount} providers, ${imported.runtimeCount + imported.machineRuntimeCount} runtime fields`,
    )
  } finally {
    progress.end()
  }
  const providerList = [...importedProviders].sort()
  const escrowLine = await resealEscrowAfterUnlockChange(command.agent, deps)
  const syncSummary = await pushAgentBundleAfterCliMutation(command.agent, deps)
  const fallbackLines = [
    `vault recovered for ${command.agent}`,
    `vault: ${email} at ${serverUrl}`,
    formatLocalUnlockStoreLine(repair.store),
    `sources imported: ${sourceImports.length}`,
    `provider credentials imported: ${providerList.length === 0 ? "none" : providerList.join(", ")}`,
    `runtime credentials imported: ${runtimeFields.length === 0 ? "none" : runtimeFields.join(", ")}`,
    `machine runtime credentials imported: ${machineRuntimeFields.length === 0 ? "none" : machineRuntimeFields.join(", ")}`,
    "credential values were not printed",
    "Keep the vault unlock secret saved outside Ouro. Another machine will need it once.",
    ...(escrowLine ? [escrowLine] : []),
    ...(syncSummary ? [syncSummary] : []),
  ]
  return writeCommandOutcome(deps, {
    title: "Credential vault",
    subtitle: `${command.agent}'s vault is back in service.`,
    summary: `Recovered credentials have been moved back into ${command.agent}'s vault.`,
    sections: [
      {
        title: "What changed",
        lines: [
          `Vault: ${email} at ${serverUrl}`,
          formatLocalUnlockStoreLine(repair.store),
          `Sources imported: ${sourceImports.length}`,
          `Provider credentials: ${providerList.length === 0 ? "none" : providerList.join(", ")}`,
          `Runtime credentials: ${runtimeFields.length === 0 ? "none" : runtimeFields.join(", ")}`,
          `Machine runtime credentials: ${machineRuntimeFields.length === 0 ? "none" : machineRuntimeFields.join(", ")}`,
          ...(escrowLine ? [escrowLine] : []),
          "secret was not printed",
          ...(syncSummary ? [syncSummary] : []),
        ],
      },
      {
        title: "Next moves",
        lines: [
          `Run ouro auth verify --agent ${command.agent} to re-check the stored providers.`,
          `Then run ${startCommand(command.agent, deps)} so Ouro can check ${command.agent} again.`,
        ],
      },
    ],
    fallbackLines,
  })
}

async function executeVaultStatus(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.status" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    const message = "SerpentGuide has no persistent credential vault. Hatch bootstrap uses selected provider credentials in memory only."
    deps.writeStdout(message)
    return message
  }
  const { config } = readAgentConfigForAgent(command.agent, deps.bundlesRoot)
  const vault = resolveVaultConfig(command.agent, config.vault)
  if (!config.vault) {
    const lines = [
      `agent: ${command.agent}`,
      `vault: ${vault.email} at ${vault.serverUrl}`,
      "vault locator: not configured in agent.json",
      "local unlock: not checked",
      "",
      `fix: Run 'ouro vault create --agent ${command.agent}' to create this agent's vault, then run 'ouro auth --agent ${command.agent} --provider <provider>'${runsOnV2(command.agent, deps) ? "" : ` and 'ouro provider refresh --agent ${command.agent}'`}.`,
    ]
    const message = lines.join("\n")
    deps.writeStdout(message)
    return message
  }
  const status = getVaultUnlockStatus({
    agentName: command.agent,
    email: vault.email,
    serverUrl: vault.serverUrl,
  }, { homeDir: deps.homeDir, store: command.store })

  const lines = [
    `agent: ${command.agent}`,
    `vault: ${vault.email} at ${vault.serverUrl}`,
    "vault locator: agent.json",
    status.store ? formatLocalUnlockStoreLine(status.store) : "local unlock store: unavailable",
    `local unlock: ${status.stored ? "available" : "missing"}`,
  ]

  if (status.stored) {
    const progress = createHumanCommandProgress(deps, "vault status")
    try {
      const runtime = await runCommandProgressPhase(
        progress,
        "reading runtime credentials",
        () => refreshRuntimeCredentialConfig(command.agent, { preserveCachedOnFailure: true }),
        (runtimeResult) => runtimeResult.ok ? runtimeResult.revision : runtimeResult.reason,
      )
      if (runtime.ok) {
        lines.push(`runtime credentials: ${summarizeRuntimeConfigFields(runtime.config).join(", ") || "none stored"} (${runtime.revision})`)
      } else {
        const missingOnV2 = runtime.reason === "missing" && runsOnV2(command.agent, deps)
        lines.push(missingOnV2 ? `runtime credentials: none stored (only ${RUNTIME_CONFIG_READERS} need them)` : `runtime credentials: ${runtime.reason} (${runtime.error})`)
        if (runtime.reason === "missing" && !missingOnV2) {
          lines.push(`  fix: Run 'ouro vault config set --agent ${command.agent} --key <field>' to store sense/integration credentials.`)
        }
      }
      const pool = await runCommandProgressPhase(
        progress,
        "reading provider credentials",
        () => refreshProviderCredentialPool(command.agent, {
          onProgress: (message) => progress.updateDetail(message),
        }),
        (poolResult) => {
          if (!poolResult.ok) return poolResult.reason
          const summary = summarizeProviderCredentialPool(poolResult.pool)
          return summary.providers.map((provider) => provider.provider).join(", ") || "none stored"
        },
      )
      if (pool.ok) {
        const summary = summarizeProviderCredentialPool(pool.pool)
        lines.push(`provider credentials: ${summary.providers.length === 0 ? "none stored" : ""}`)
        for (const provider of summary.providers) {
          lines.push(`  ${provider.provider}: credential fields ${provider.credentialFields.join(", ") || "none"}, config fields ${provider.configFields.join(", ") || "none"}`)
        }
      } else {
        lines.push(`provider credentials: unavailable (${pool.error})`)
      }
    } finally {
      progress.end()
    }
  } else {
    lines.push("")
    lines.push(status.fix)
  }

  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

const RUNTIME_CONFIG_KEY_SEGMENT = /^[A-Za-z][A-Za-z0-9_-]*$/
const FORBIDDEN_RUNTIME_CONFIG_KEY_SEGMENTS = new Set(["__proto__", "prototype", "constructor"])

// Only the names the agent's product reads bare may stand alone; every other key is a dotted path, so a mistyped key
// cannot replace a whole section with a string.
function parseRuntimeConfigKey(agent: string, key: string): string[] {
  const topLevelKeys = productTopLevelConfigKeys(agent)
  const segments = key.split(".").map((segment) => segment.trim()).filter(Boolean)
  if (segments.length < 2 && !(segments.length === 1 && topLevelKeys.includes(segments[0]!))) {
    throw new Error(`runtime config key must be a dotted path such as bluebubbles.password${topLevelKeys.length > 0 ? `, or one of ${topLevelKeys.join(", ")}` : ""}`)
  }
  for (const segment of segments) {
    if (!RUNTIME_CONFIG_KEY_SEGMENT.test(segment) || FORBIDDEN_RUNTIME_CONFIG_KEY_SEGMENTS.has(segment)) {
      throw new Error(`invalid runtime config key segment '${segment}'`)
    }
  }
  return segments
}

function setRuntimeConfigValue(
  agent: string,
  config: RuntimeCredentialConfig,
  key: string,
  value: string,
): RuntimeCredentialConfig {
  const segments = parseRuntimeConfigKey(agent, key)
  const next: RuntimeCredentialConfig = JSON.parse(JSON.stringify(config)) as RuntimeCredentialConfig
  let cursor: Record<string, unknown> = next
  for (const segment of segments.slice(0, -1)) {
    const existing = cursor[segment]
    if (!existing || typeof existing !== "object" || Array.isArray(existing)) {
      cursor[segment] = {}
    }
    cursor = cursor[segment] as Record<string, unknown>
  }
  cursor[segments[segments.length - 1]!] = value
  return next
}

function summarizeRuntimeConfigFields(config: RuntimeCredentialConfig): string[] {
  const fields: string[] = []
  const visit = (prefix: string, value: unknown): void => {
    if (!value || typeof value !== "object" || Array.isArray(value)) {
      fields.push(prefix)
      return
    }
    for (const [key, child] of Object.entries(value)) {
      visit(prefix ? `${prefix}.${key}` : key, child)
    }
  }
  visit("", config)
  return fields.filter(Boolean).sort()
}

function isSensitiveRuntimeConfigKey(key: string): boolean {
  const lastSegment = key.split(".").pop()!
  return /(password|secret|token|api[-_]?key|key)$/i.test(lastSegment)
}

export function currentMachineId(deps: OuroCliDeps): string {
  return loadOrCreateMachineIdentity({
    homeDir: providerCliHomeDir(deps),
    now: () => providerCliNow(deps),
  }).machineId
}

type PresenceCliCommand = Extract<ResolvedOuroCliCommand, { kind: "presence.join" | "presence.handoff" | "presence.status" | "presence.failover" | "presence.location" }>

async function executePresence(command: PresenceCliCommand, deps: OuroCliDeps): Promise<string> {
  const homeDir = providerCliHomeDir(deps)
  if (command.kind === "presence.location") {
    writeLocalPresenceSettings({ ...readLocalPresenceSettings(homeDir, {}), location: command.location }, homeDir)
    const message = `this machine's location is now ${command.location}. Only agents on v1 whose presence roster includes this machine read it; agents on ouro-v2 don't.`
    deps.writeStdout(message)
    return message
  }
  const identity = loadOrCreateMachineIdentity({ homeDir, now: () => providerCliNow(deps) })
  /* v8 ignore next -- production default: uses real bundles root @preserve */
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  const agentRoot = path.join(bundlesRoot, `${command.agent}.ouro`)
  if (command.kind === "presence.status") {
    const settings = readLocalPresenceSettings(homeDir)
    let agentJson: unknown = null
    try {
      agentJson = JSON.parse(fs.readFileSync(path.join(agentRoot, "agent.json"), "utf-8"))
    } catch {
      return returnCliFailure(deps, `cannot read ${command.agent}'s agent.json in ${agentRoot}`)
    }
    const presence = readPresence(agentJson, settings.enabled, readPeerRecords(agentRoot), readFailoverLeases(agentRoot))
    if (command.json) {
      const json = JSON.stringify(presenceStatusJson({ presence, machineId: identity.machineId, settings }))
      deps.writeStdout(json)
      return json
    }
    const message = renderPresenceStatus({
      agent: command.agent,
      presence,
      flagEnabled: settings.enabled,
      machineId: identity.machineId,
      now: new Date(providerCliNow(deps)),
    })
    deps.writeStdout(message)
    return message
  }
  if (command.kind === "presence.failover") {
    const result = presenceFailover({ agent: command.agent, agentRoot, machineId: identity.machineId, action: command.action, sense: command.sense,
      reason: command.reason, now: new Date(providerCliNow(deps)), presence: readPresenceForAgent(agentRoot, { homeDir }) })
    if (!result.ok) return returnCliFailure(deps, result.message)
    deps.writeStdout(result.message)
    return result.message
  }
  if (command.kind === "presence.handoff") {
    const result = await handoffPresenceSense({ agent: command.agent, bundlesRoot, sense: command.sense, target: command.machine })
    if (!result.ok) return returnCliFailure(deps, result.message)
    deps.writeStdout(result.message)
    return result.message
  }
  const result = await joinPresenceRoster({
    agent: command.agent,
    bundlesRoot,
    machineId: identity.machineId,
    machineName: command.name ?? machineDisplayName(os.hostname(), identity.machineId),
    role: command.role ?? "peer",
    minVersion: getPackageVersion(),
  })
  if (!result.ok) return returnCliFailure(deps, result.message)
  writeLocalPresenceSettings({ ...readLocalPresenceSettings(homeDir, {}), enabled: true }, homeDir)
  const message = `${result.message}\npresence is on for this machine (~/.ouro-cli/presence.json); restart the daemon with \`ouro up\` so it follows the roster.`
  deps.writeStdout(message)
  return message
}

async function executeAgentMove(command: Extract<OuroCliCommand, { kind: "agent.move" }>, deps: OuroCliDeps): Promise<string> {
  const identity = loadOrCreateMachineIdentity({ homeDir: providerCliHomeDir(deps), now: () => providerCliNow(deps) })
  /* v8 ignore next -- production default: uses real bundles root @preserve */
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  const discover = () => listAllBundleAgents({ bundlesRoot, machineId: identity.machineId })
  const fallbackBefore = new Set(discover().filter((row) => row.homeState === "fallback").map((row) => row.name))
  const result = await moveAgentHomeHere({
    agent: command.agent,
    machineId: identity.machineId,
    machineName: machineDisplayName(os.hostname(), identity.machineId),
    bundlesRoot,
    now: () => providerCliNow(deps),
  })
  if (!result.ok) return returnCliFailure(deps, result.message)

  const lines = [result.message]
  if (result.changed) {
    lines.push("Run `ouro up` to start it here. A machine still running it stops it within about a minute of seeing the move (its daemon checks the bundle's remote every minute) and reports a lease conflict in `ouro status`.")
    const stopping = discover().filter((row) => row.homeState === "unclaimed" && fallbackBefore.has(row.name)).map((row) => row.name)
    if (stopping.length > 0) {
      lines.push(`This machine now runs only agents homed here, so these agents without a home stop running here: ${stopping.join(", ")}. Keep one here with \`ouro move <agent> here\`.`)
    }
  }
  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

const DEFAULT_RUNTIME_APPLY_TIMEOUT_MS = 15_000
const DEFAULT_RUNTIME_APPLY_POLL_INTERVAL_MS = 500
const DEFAULT_DAEMON_STATUS_TIMEOUT_MS = 4_000
const DEFAULT_AGENT_RESTART_TIMEOUT_MS = 8_000
const CONNECT_PROVIDER_CHOICES: AgentProvider[] = ["openai-compatible", "openai-compatible-gemini", "openai-codex", "anthropic", "minimax", "azure", "github-copilot"]

function hasRuntimeConfigValue(config: RuntimeCredentialConfig, key: string): boolean {
  return readRuntimeConfigString(config, key) !== null
}

function readRuntimeConfigBoolean(config: RuntimeCredentialConfig, key: string): boolean | null {
  const segments = key.split(".")
  let cursor: unknown = config
  for (const segment of segments) {
    if (!cursor || typeof cursor !== "object" || Array.isArray(cursor)) return null
    cursor = (cursor as Record<string, unknown>)[segment]
  }
  /* v8 ignore next -- boolean runtime config parsing is exercised through connect/status mode branches; non-boolean leaf is defensive @preserve */
  return typeof cursor === "boolean" ? cursor : null
}

function readRuntimeConfigString(config: RuntimeCredentialConfig, key: string): string | null {
  const segments = key.split(".")
  let cursor: unknown = config
  for (const segment of segments) {
    if (!cursor || typeof cursor !== "object" || Array.isArray(cursor)) return null
    cursor = (cursor as Record<string, unknown>)[segment]
  }
  return typeof cursor === "string" && cursor.trim().length > 0 ? cursor : null
}

function runtimeConfigReadStatus(
  runtime: Extract<RuntimeCredentialConfigReadResult, { ok: false }>,
): "missing" | "locked" | "needs attention" {
  if (runtime.reason === "missing") return "missing"
  if (/locked/i.test(runtime.error)) return "locked"
  return "needs attention"
}

function cliNowMs(deps: OuroCliDeps): number {
  return (deps.now ?? Date.now)()
}

function cliSleep(deps: OuroCliDeps, ms: number): Promise<void> {
  if (deps.sleep) return deps.sleep(ms)
  return new Promise((resolve) => setTimeout(resolve, ms))
}

async function withCliTimeout<T>(timeoutMs: number, label: string, run: () => Promise<T>): Promise<T> {
  let timer!: NodeJS.Timeout
  try {
    return await Promise.race([
      run(),
      new Promise<T>((_, reject) => {
        timer = setTimeout(() => reject(new Error(label)), timeoutMs)
      }),
    ])
  } finally {
    clearTimeout(timer)
  }
}

async function promptRuntimeConfigValue(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.config.set" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.value !== undefined) return command.value
  // A file (or /dev/stdin) keeps a secret out of argv, so a script can store one without a terminal.
  if (command.valueFile !== undefined) return readSecretValueFile("--value-file", command.valueFile)
  if (isSensitiveRuntimeConfigKey(command.key)) {
    if (!deps.promptSecret) {
      throw needsTerminal("secret entry requires an interactive terminal so the value can be hidden. Re-run without --value in a terminal, or pass --value only from a trusted non-logged script.")
    }
    return deps.promptSecret(`Value for ${command.key}: `)
  }
  const prompt = deps.promptInput
  return prompt ? prompt(`Value for ${command.key}: `) : ""
}

/** The `ouro` commands that read the runtime items whatever the agent runs on. ouro-v2 and its senses read neither item. */
const RUNTIME_CONFIG_READERS = "ouro's mail, account, rsvp and a2a identity commands"

function runtimeConfigReaderNote(agent: string): string {
  return `${agent} runs on ouro-v2. ouro-v2 and its senses don't read this; ${RUNTIME_CONFIG_READERS} do. A sense takes its settings from the command that starts it: ${V2_SENSE_SETUP}`
}

function runtimeScopeLabel(scope: RuntimeConfigScope): string {
  return scope === "machine" ? "this machine's vault runtime config item" : "the agent vault runtime/config item"
}

async function storeRuntimeConfigKeys(input: {
  agent: string
  entries: Array<{ key: string; value: string }>
  scope: RuntimeConfigScope
  deps: OuroCliDeps
  onProgress?: (message: string) => void
}): Promise<{ revision: string; itemPath: string; machineId?: string }> {
  const machineId = input.scope === "machine" ? currentMachineId(input.deps) : undefined
  input.onProgress?.("checking existing runtime config")
  let nextConfig: RuntimeCredentialConfig = {}
  if (input.scope !== "machine") {
    const current = await refreshRuntimeCredentialConfig(input.agent, { preserveCachedOnFailure: true })
    if (!current.ok && current.reason !== "missing") {
      throw new Error(`cannot read existing runtime credentials from ${current.itemPath}: ${current.error}`)
    }
    nextConfig = current.ok ? current.config : {}
  }
  for (const entry of input.entries) {
    input.onProgress?.(`storing ${entry.key} in ${runtimeScopeLabel(input.scope)}`)
    nextConfig = setRuntimeConfigValue(input.agent, nextConfig, entry.key, entry.value)
  }
  const stored = input.scope === "machine"
    ? await mergeMachineRuntimeCredentialConfig(input.agent, machineId!, nextConfig, providerCliNow(input.deps))
    : await upsertRuntimeCredentialConfig(input.agent, nextConfig, providerCliNow(input.deps))
  input.onProgress?.(`stored ${input.entries.map((entry) => entry.key).join(", ")}; credential values were not printed`)
  return { revision: stored.revision, itemPath: stored.itemPath, ...(machineId ? { machineId } : {}) }
}

async function storeRuntimeConfigKey(input: {
  agent: string
  key: string
  value: string
  scope: RuntimeConfigScope
  deps: OuroCliDeps
  onProgress?: (message: string) => void
}): Promise<{ revision: string; itemPath: string; machineId?: string }> {
  return storeRuntimeConfigKeys({
    agent: input.agent,
    entries: [{ key: input.key, value: input.value }],
    scope: input.scope,
    deps: input.deps,
    onProgress: input.onProgress,
  })
}

function readRuntimeApplyWorker(
  payload: NonNullable<ReturnType<typeof parseStatusPayload>>,
  agent: string,
): { agent: string; worker: string; status: string; errorReason: string | null; fixHint: string | null } | null {
  return payload.workers.find((worker) => worker.agent === agent) ?? null
}

async function applyRuntimeChangeToRunningAgent(
  agent: string,
  deps: OuroCliDeps,
  onProgress?: (message: string) => void,
  options: { skipRestartConfigCheck?: boolean } = {},
): Promise<string> {
  try {
    onProgress?.("checking whether Ouro is already running")
    const alive = await deps.checkSocketAlive(deps.socketPath)
    if (!alive) return "daemon is not running; next `ouro up` will load the change"

    onProgress?.(`asking Ouro to reload ${agent}`)
    const response = await withCliTimeout(
      DEFAULT_AGENT_RESTART_TIMEOUT_MS,
      "daemon restart request timed out",
      () => deps.sendCommand(deps.socketPath, options.skipRestartConfigCheck
        ? { kind: "agent.restart", agent, skipConfigCheck: true }
        : { kind: "agent.restart", agent }),
    )
    if (!response.ok) return `daemon restart skipped: ${response.error ?? response.message ?? "unknown daemon error"}`
    if (typeof response.message === "string" && response.message.startsWith("restart skipped")) {
      return response.message
    }

    const deadline = cliNowMs(deps) + DEFAULT_RUNTIME_APPLY_TIMEOUT_MS
    onProgress?.(`waiting for ${agent} to come back\n- reload request accepted`)
    while (cliNowMs(deps) < deadline) {
      try {
        const statusResponse = await withCliTimeout(
          DEFAULT_DAEMON_STATUS_TIMEOUT_MS,
          "daemon status timed out",
          () => deps.sendCommand(deps.socketPath, { kind: "daemon.status" }),
        )
        if (statusResponse.ok) {
          const payload = parseStatusPayload(statusResponse.data)
          if (!payload) {
            onProgress?.("waiting for Ouro to confirm the reload\n- daemon status did not include structured worker state")
            return "restart requested; daemon status is unavailable, so verify with `ouro status` if needed"
          }
          const worker = readRuntimeApplyWorker(payload, agent)
          if (!worker) {
            onProgress?.(`waiting for ${agent} to come back\n- ${agent} is not listed by daemon yet`)
          } else if (worker.status === "running") {
            onProgress?.(`waiting for ${agent} to come back\n- daemon reports ${agent}/${worker.worker} running`)
            return `restarted ${agent} and the daemon reports it running`
          } else if (worker.status === "crashed") {
            onProgress?.(`waiting for ${agent} to come back\n- daemon reports ${agent}/${worker.worker} crashed`)
            return `restart requested, but ${agent}/${worker.worker} crashed before reporting running${worker.errorReason ? `: ${worker.errorReason}` : worker.fixHint ? `: ${worker.fixHint}` : ""}`
          } else {
            onProgress?.(`waiting for ${agent} to come back\n- current worker state: ${worker.status}`)
          }
        } else {
          onProgress?.(`waiting for ${agent} to come back\n- latest status check: ${statusResponse.error ?? statusResponse.message ?? "unknown error"}`)
        }
      } catch (error) {
        onProgress?.(`waiting for ${agent} to come back\n- latest status check: ${error instanceof Error ? error.message : String(error)}`)
      }
      if (cliNowMs(deps) >= deadline - DEFAULT_RUNTIME_APPLY_POLL_INTERVAL_MS) break
      await cliSleep(deps, DEFAULT_RUNTIME_APPLY_POLL_INTERVAL_MS)
    }
    return `restart requested, but ${agent} did not report running before timeout. The change is stored; run \`ouro status\` or \`ouro up\` if it still looks stale.`
  } catch (error) {
    return `daemon restart skipped: ${error instanceof Error ? error.message : String(error)}`
  }
}

async function applyLocalSenseChangeToRunningDaemon(
  agent: string,
  senseLabel: string,
  deps: OuroCliDeps,
  onProgress?: (message: string) => void,
): Promise<string> {
  try {
    onProgress?.("checking whether Ouro is already running")
    const alive = await deps.checkSocketAlive(deps.socketPath)
    if (!alive) return "daemon is not running; next `ouro up` will load the change"

    onProgress?.(`restarting Ouro so ${senseLabel} is attached in the live sense manager`)
    const stopped = await withCliTimeout(
      DEFAULT_AGENT_RESTART_TIMEOUT_MS,
      "daemon stop request timed out",
      () => deps.sendCommand(deps.socketPath, { kind: "daemon.stop" }),
    )
    if (!stopped.ok) return `daemon restart skipped: ${stopped.error ?? stopped.message ?? "unknown daemon error"}`

    deps.cleanupStaleSocket(deps.socketPath)
    const started = await ensureDaemonRunning({
      ...deps,
      reportDaemonStartupPhase: (message) => onProgress?.(message),
    }, { initialAlive: false })
    if (!started.ok) return `daemon restart requested, but startup failed: ${started.message}`
    return `restarted Ouro; ${senseLabel} is loaded for ${agent}`
  } catch (error) {
    return `daemon restart skipped: ${error instanceof Error ? error.message : String(error)}`
  }
}

async function executeVaultConfigSet(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.config.set" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide does not have persistent runtime credentials. Store credentials in the hatchling agent vault.")
  }
  const scope = command.scope ?? "agent"
  const value = await promptRuntimeConfigValue(command, deps)
  if (!value) {
    throw new Error("vault config set requires --value <value> or an interactive prompt")
  }
  const progress = createHumanCommandProgress(deps, "vault config set")
  let stored: Awaited<ReturnType<typeof storeRuntimeConfigKey>> | undefined
  try {
    stored = await runCommandProgressPhase(
      progress,
      "storing runtime credential",
      () => storeRuntimeConfigKey({
        agent: command.agent,
        key: command.key,
        value,
        scope,
        deps,
        onProgress: (message) => progress.updateDetail(message),
      }),
      (result) => result.revision,
    )
  } finally {
    progress.end()
  }
  /* v8 ignore next -- defensive: storeRuntimeConfigKey either returns or throws @preserve */
  if (!stored) throw new Error(`vault config set failed for ${command.agent}: no stored runtime credential result`)
  const message = [
    `stored ${command.key} for ${command.agent} in ${runtimeScopeLabel(scope)}`,
    `runtime credentials: ${stored.revision}`,
    `item: ${stored.itemPath}`,
    "value was not printed",
    ...(runsOnV2(command.agent, deps) ? [runtimeConfigReaderNote(command.agent)] : []),
  ].join("\n")
  deps.writeStdout(message)
  return message
}

async function executeVaultConfigStatus(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.config.status" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    const message = "SerpentGuide has no persistent runtime credentials. Hatch bootstrap stores selected credentials in the hatchling vault."
    deps.writeStdout(message)
    return message
  }
  const scopes = command.scope === "all" ? ["agent", "machine"] as const : [command.scope ?? "agent"] as const
  const lines = [`agent: ${command.agent}`]
  const onV2 = runsOnV2(command.agent, deps)
  const progress = createHumanCommandProgress(deps, "vault config status")
  try {
    for (const scope of scopes) {
      const machineId = scope === "machine" ? currentMachineId(deps) : undefined
      const runtime = await runCommandProgressPhase(
        progress,
        `reading ${scope} runtime config`,
        () => scope === "machine"
          ? refreshMachineRuntimeCredentialConfig(command.agent, machineId!, { preserveCachedOnFailure: true })
          : refreshRuntimeCredentialConfig(command.agent, { preserveCachedOnFailure: true }),
        (runtimeResult) => runtimeResult.ok ? runtimeResult.revision : runtimeResult.reason,
      )
      if (scopes.length > 1) lines.push("")
      lines.push(`${scope} runtime config item: ${runtime.itemPath}`)
      if (runtime.ok) {
        lines.push(`status: available (${runtime.revision})`)
        const fields = summarizeRuntimeConfigFields(runtime.config)
        lines.push(`fields: ${fields.length === 0 ? "none stored" : fields.join(", ")}`)
      } else if (onV2 && runtime.reason === "missing") {
        lines.push("status: none stored")
      } else {
        lines.push(`status: ${runtime.reason}`)
        lines.push(`error: ${runtime.error}`)
        lines.push(runtime.reason === "missing"
          ? `fix: Run 'ouro vault config set --agent ${command.agent} --key <field>${scope === "machine" ? " --scope machine" : ""}' to store runtime credentials.`
          : `fix: ${vaultUnlockReplaceRecoverFix(command.agent, "Then retry 'ouro vault config status'.")}`)
      }
    }
  } finally {
    progress.end()
  }
  if (onV2) lines.push("", runtimeConfigReaderNote(command.agent))
  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

type VaultItemSecretPayload = {
  schemaVersion: 1
  updatedAt: string
  publicFields: Record<string, string>
  secretFields: Record<string, string>
}

function parseVaultItemPublicFields(fields: string[] | undefined): Record<string, string> {
  const parsed: Record<string, string> = {}
  for (const field of fields ?? []) {
    const separator = field.indexOf("=")
    const key = normalizeVaultItemFieldName(field.slice(0, separator))
    parsed[key] = field.slice(separator + 1)
  }
  return parsed
}

function uniqueVaultItemSecretFields(command: Extract<ResolvedOuroCliCommand, { kind: "vault.item.set" }>): string[] {
  const fields = command.template ? vaultItemTemplateSecretFields(command.template) : []
  for (const field of command.secretFields ?? []) {
    if (!fields.includes(field)) fields.push(field)
  }
  return fields
}

function vaultItemCompatibilityNotice(command: { compatibilityAlias?: string }): string[] {
  if (command.compatibilityAlias !== PORKBUN_OPS_COMPATIBILITY_ALIAS) return []
  return ["deprecated compatibility alias: use ouro vault item set --template porkbun-api"]
}

function freeformVaultItemReservedMessage(itemName: string): string | undefined {
  if (itemName.startsWith("providers/")) {
    return `Vault item "${itemName}" is reserved for harness-managed workflows. Use ouro auth or ouro connect for provider credentials.`
  }
  if (itemName === COPIES_KEY_ITEM) {
    return `Vault item "${itemName}" is reserved for harness-managed workflows. Use ouro vault copies-key.`
  }
  if (itemName.startsWith(A2A_KEYS_PREFIX)) {
    return `Vault item "${itemName}" is reserved for harness-managed workflows. The agent's sense-a2a saves its key there by itself.`
  }
  if (itemName === "runtime/config" || /^runtime\/machines\/[^/]+\/config$/.test(itemName)) {
    return `Vault item "${itemName}" is reserved for harness-managed workflows. Change it with ouro connect or ouro vault config.`
  }
  return undefined
}

function assertFreeformVaultItemWritable(itemName: string): void {
  const reservedMessage = freeformVaultItemReservedMessage(itemName)
  if (reservedMessage) throw new Error(reservedMessage)
}

function ordinaryItemPath(item: string): boolean {
  return !freeformVaultItemReservedMessage(item)
    && !/^(?:runtime|user-profile|ops\/bitwarden)(?:\/|$)/.test(item)
    && !item.split("/").some(part => !part || part === "." || part === "..")
}

function vaultItemPipeline({ agent, item, secretField }: { agent: string; item: string; secretField?: string }): string {
  const field = secretField ? ` --secret-field ${shellArg(secretField)}` : ""
  return `ouro vault item get --agent ${shellArg(agent)} --item ${shellArg(item)}${field} | your-command`
}

/** Why this login may not read `agent`'s items, and what puts it right. Nothing when it may. */
async function vaultItemRefusal(agent: string, deps: OuroCliDeps): Promise<string | undefined> {
  if (agent === "SerpentGuide" || (deps.whoamiInfo && runtimeContextAgentName(deps) !== agent)) {
    return "an agent reads only its own vault, and this command isn't running as the agent it names. Pass your own name as --agent."
  }
  const root = agentBundleRoot(agent, deps)
  const friends = path.join(root, "friends")
  // A read must not create a bundle, link a caller or raise their trust.
  const folders = [root, friends].map(folder => fs.lstatSync(folder, { throwIfNoEntry: false }))
  if (!folders.every(folder => folder?.isDirectory())) {
    return "this machine has no folder of friend records for that agent. Check the name, or run this where the agent lives."
  }
  const { FileFriendStore, isLocalMachineOwnerIdentity, machineOwnerUsername } = await import("@ouro.bot/friends")
  const login = machineOwnerUsername()
  const records = await new FileFriendStore(friends).listAll()
  const family = records.filter(record => record.kind !== "agent" && record.trustLevel === "family" && record.admissionState !== "revoked")
  const namesLogin = (record: (typeof records)[number]) => record.externalIds.some(id => isLocalMachineOwnerIdentity(id.provider, id.externalId, login))
  const linked = family.filter(namesLogin).length
  if (linked === 1) return undefined
  const look = `See them with ouro friend list --agent ${shellArg(agent)}`
  if (linked > 1) return `${linked} active family records are linked to this local login, so which of them is the owner isn't clear. ${look}, then leave the link on one.`
  if (records.some(namesLogin)) return `the records linked to this local login aren't an active family person's. ${look}, then have the owner correct the trust, or run this as the owner.`
  // An agent with a login of its own has no record there. Its bundle's folders belong to that login, which no other login can arrange.
  const uid = process.getuid?.()
  if (family.length > 0 && uid !== undefined && folders.every(folder => folder!.uid === uid)) return undefined
  return `no active family record is linked to this local login, and it isn't the agent's own login, the one its bundle belongs to. ${look}, then run this as the agent or its linked owner.`
}

function porkbunAccountForCompatibility(command: Extract<ResolvedOuroCliCommand, { kind: "vault.item.set" | "vault.item.status" }>): string | undefined {
  if (command.compatibilityAlias !== PORKBUN_OPS_COMPATIBILITY_ALIAS) return undefined
  return normalizePorkbunOpsAccount(porkbunOpsAccountFromItemName(command.item))
}

const PORKBUN_OPS_PROMPT_LABELS = {
  apiKey: (account: string) => `Porkbun API key for ${account}: `,
  secretApiKey: (account: string) => `Porkbun Secret API key for ${account}: `,
} as const

const PORKBUN_OPS_VALIDATION_LABELS = {
  apiKey: "Porkbun API key",
  secretApiKey: "Porkbun Secret API key",
} as const

function vaultItemTemplatePromptLabel(command: Extract<ResolvedOuroCliCommand, { kind: "vault.item.set" }>, field: string, account?: string): string {
  if (command.compatibilityAlias === PORKBUN_OPS_COMPATIBILITY_ALIAS) {
    return PORKBUN_OPS_PROMPT_LABELS[field as keyof typeof PORKBUN_OPS_PROMPT_LABELS](account!)
  }
  return `Secret field ${field} for ${command.item}: `
}

function vaultItemSecretValidationLabel(command: Extract<ResolvedOuroCliCommand, { kind: "vault.item.set" }>, field: string): string {
  if (command.compatibilityAlias === PORKBUN_OPS_COMPATIBILITY_ALIAS) {
    return PORKBUN_OPS_VALIDATION_LABELS[field as keyof typeof PORKBUN_OPS_VALIDATION_LABELS]
  }
  return `Secret field ${field}`
}

/** The key an agent's copies encrypt their notes to each other with, kept in the agent's vault. */
const COPIES_KEY_ITEM = "runtime/copies-key"

function isCopiesKey(text: string): boolean {
  return Buffer.from(text, "base64").length === 32
}

/**
 * Puts the vault's key in the bundle's `state/copies.key`, where the v2 daemon reads it. The first
 * copy puts its key in the vault; the vault's wins on every other one.
 */
async function executeVaultCopiesKey(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.copies-key" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent credential vault, and no copies.")
  }
  const file = path.join(providerCliAgentRoot(command, deps), "state", "copies.key")
  const here = fs.existsSync(file) ? fs.readFileSync(file, "utf-8").trim() : ""
  const store = getCredentialStore(command.agent)
  const known = !command.fresh && (await store.get(COPIES_KEY_ITEM)) !== null
  if (!known) {
    await store.store(COPIES_KEY_ITEM, {
      password: isCopiesKey(here) && !command.fresh ? here : randomBytes(32).toString("base64"),
      notes: "The key this agent's copies encrypt their notes to each other with. Made by ouro; every copy fetches it.",
    })
  }
  // Read back even when just stored: another copy may have stored one at the same moment.
  const key = (await store.getRawSecret(COPIES_KEY_ITEM, "password")).trim()
  if (!isCopiesKey(key)) {
    throw new Error(`vault:${command.agent}:${COPIES_KEY_ITEM} does not hold a 32-byte key. Nothing was changed on this machine.`)
  }
  if (key !== here) {
    writeFileAtomicSync(file, `${key}\n`)
  }
  const message = [
    known ? `${command.agent}'s copies key is in the vault` : `put ${command.agent}'s ${command.fresh ? "new " : ""}copies key in the vault`,
    `item: vault:${command.agent}:${COPIES_KEY_ITEM}`,
    key === here ? "this machine already had it" : `saved for this machine: ${file}`,
    ...(command.fresh ? ["the other machines fetch it by themselves within about 20 minutes, or at once with ouro vault copies-key"] : []),
    "secret values were not printed",
  ].join("\n")
  deps.writeStdout(message)
  return message
}

async function executeVaultShare(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.share" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent credential vault, so it has nothing to share.")
  }
  const shared = await shareSecret(command.agent, command.item, undefined, { website: command.website, name: command.name })
  const where = `"${shared.name}" in collection "${shared.collection}" of "${shared.organization}"`
  const message = [
    shared.outcome === "added" ? `added ${where}`
      : shared.outcome === "updated" ? `updated ${where}`
        : `${where} already has the same values; nothing was written`,
    `from: vault:${command.agent}:${command.item}`,
    ...(shared.website ? [`website: ${shared.website}`] : []),
    ...(shared.username && !shared.website ? [`no website, so no password manager will offer it. If people sign in with it, add one: ouro vault share --agent ${command.agent} --item ${command.item} --website <url> --why "<who asked you, and what they said>"`] : []),
    ...(shared.kept ? [`kept the copy's own ${shared.kept.join(" and ")}, not the one given: a person may have chosen it, so ask them before it changes`] : []),
    ...(shared.outcome === "unchanged" ? [] : ["read back from Bitwarden: the values match"]),
    "secret values were not printed",
  ].join("\n")
  deps.writeStdout(message)
  return message
}

async function executeVaultSharedLogin(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.shared-login" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const { readSharedLogin } = await import("../../repertoire/tools-shared-logins")
  const { text, code } = await readSharedLogin(command.agent, command.item ?? "")
  switch (code) {
    case "shared-logins-not-set-up":
    case "shared-login-not-found":
    case "shared-login-ambiguous":
    case "shared-logins-read-failed":
      throw Object.assign(new Error(text), { code })
    case undefined:
      deps.writeStdout(text)
      return text
  }
}

/**
 * Hands the v2 daemon the agent's Copilot credential from its vault, for a machine whose keychain
 * lost v2's copy. It reads the vault with this machine's saved unlock, as every other vault command
 * does, and writes only to a pipe. With `--save-from` it saves the one `ouro-v2 auth` was given
 * there instead, so the vault has a copy, and prints no value.
 */
async function executeVaultProviderCredential(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.provider-credential" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.saveFrom) return saveVaultProviderCredential(command.agent, command.saveFrom, deps)
  if (deps.isTTY ?? process.stdout.isTTY === true) {
    throw Object.assign(
      new Error("ouro vault provider-credential prints a credential, so it writes only to a pipe. The v2 daemon runs it by itself; to see whether the vault has the credential, run ouro vault item status --item providers/github-copilot."),
      { code: "private-protocol-required" },
    )
  }
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent credential vault, and no provider credentials.")
  }
  const { copilotCredentialFromRecord } = await import("../../repertoire/v2-provider-vault")
  const found = await readProviderCredentialRecord(command.agent, "github-copilot", deps)
  if (!found.ok) {
    throw Object.assign(new Error(found.error), {
      code: found.reason === "missing" ? "provider-item-missing" : "vault-read-failed",
    })
  }
  const payload = JSON.stringify(copilotCredentialFromRecord(found.record))
  deps.writeStdout(payload)
  return payload
}

/**
 * Hands `sense-a2a` the agent's A2A key for `--did` from its vault, for a machine that lost it, and only through a pipe. With
 * `--save-from` it saves the key in that file there instead, and prints no value.
 */
async function executeVaultA2AKey(command: Extract<ResolvedOuroCliCommand, { kind: "vault.a2a-key" }>, deps: OuroCliDeps): Promise<string> {
  const { agent, did, saveFrom } = command
  if (agent === "SerpentGuide") throw new Error("SerpentGuide has no persistent credential vault, and no A2A key.")
  if (did && (deps.isTTY ?? process.stdout.isTTY === true)) {
    throw Object.assign(
      new Error(`ouro vault a2a-key --did prints a private key, so it writes only to a pipe. sense-a2a runs it by itself; to see which keys the vault has, run ouro vault item list --agent ${agent}.`),
      { code: "private-protocol-required" },
    )
  }
  const keyFile = saveFrom
    ? await parseA2AKeyFile(readSecretValueFile("--save-from", saveFrom))
      .catch((error: Error) => { throw Object.assign(error, { code: "a2a-key-unsupported" }) })
    : undefined
  try {
    if (keyFile) {
      const { item, added } = await saveVaultA2AKey(getCredentialStore(agent), keyFile)
      const message = `${added ? `saved ${agent}'s A2A key in the vault` : `the vault already has ${agent}'s A2A key`}\ndid: ${keyFile.did}\nitem: vault:${agent}:${item}\nsecret values were not printed`
      deps.writeStdout(message)
      return message
    }
    const text = await readVaultA2AKey(getCredentialStore(agent), did!)
    if (text === null) throw Object.assign(new Error(`${agent}'s vault has no A2A key for ${did}.`), { code: "a2a-key-missing" })
    deps.writeStdout(text)
    return text
  } catch (error) {
    // The vault throws only Error objects, some with a code of their own that means nothing here.
    const known = error as Error & { code?: string }
    if (known.code === "usage" || known.code === "a2a-key-missing") throw known
    throw Object.assign(new Error(known.message), { code: saveFrom ? "vault-write-failed" : "vault-read-failed" })
  }
}

async function saveVaultProviderCredential(agent: string, file: string, deps: OuroCliDeps): Promise<string> {
  if (agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent credential vault, and no provider credentials.")
  }
  const { copilotCredentialFromV2 } = await import("../../repertoire/v2-provider-vault")
  let credential: { githubToken: string; baseUrl?: string }
  try {
    credential = copilotCredentialFromV2(readSecretValueFile("--save-from", file))
  } catch (error) {
    // Both throw only Error objects.
    throw Object.assign(new Error((error as Error).message), { code: "provider-credential-unsupported" })
  }
  try {
    await upsertProviderCredential({
      agentName: agent,
      provider: "github-copilot",
      credentials: { githubToken: credential.githubToken },
      config: credential.baseUrl ? { baseUrl: credential.baseUrl } : {},
      provenance: { source: "manual" },
    })
  } catch (error) {
    /* v8 ignore next -- the vault client throws Error objects; a bare value is still reported @preserve */
    throw Object.assign(new Error(error instanceof Error ? error.message : String(error)), { code: "vault-write-failed" })
  }
  const message = [
    `saved ${agent}'s github-copilot credential in the vault`,
    `item: vault:${agent}:providers/github-copilot`,
    "secret values were not printed",
  ].join("\n")
  deps.writeStdout(message)
  return message
}

// 64 KiB: Copilot 2026-12-22, bound memory on a runaway pipe while allowing multiline keys; conservative guess.
const MAX_VAULT_ITEM_STDIN_BYTES = 64 * 1024

async function readVaultItemStdin(): Promise<string> {
  const input = process.stdin
  if (input.isTTY) throw new Error("--secret-stdin cannot read from a terminal. Pipe the secret or omit the flag for a hidden prompt.")
  const chunks: Buffer[] = []
  let size = 0
  try {
    for await (const chunk of input) {
      const bytes = Buffer.from(chunk)
      size += bytes.length
      if (size > MAX_VAULT_ITEM_STDIN_BYTES) break
      chunks.push(bytes)
    }
  } catch {
    throw new Error("Could not read --secret-stdin. Check the pipe and retry.")
  }
  if (size > MAX_VAULT_ITEM_STDIN_BYTES) throw new Error("--secret-stdin exceeds 64 KiB. Pipe only the secret.")
  const bytes = Buffer.concat(chunks)
  if (!isUtf8(bytes) || bytes.includes(0)) throw new Error("--secret-stdin requires UTF-8 text without NUL bytes.")
  const value = bytes.toString("utf8").replace(/\r?\n$/, "")
  if (!value.trim()) throw new Error("--secret-stdin cannot be blank. Pipe a non-empty secret.")
  return value
}

async function executeVaultItemSet(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.item.set" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent credential vault. Store vault items in the owning agent vault.")
  }
  if (!command.compatibilityAlias) assertFreeformVaultItemWritable(command.item)
  const account = porkbunAccountForCompatibility(command)
  const secretFieldNames = uniqueVaultItemSecretFields(command)
  const publicFields = parseVaultItemPublicFields(command.publicFields)
  if (account && !publicFields.account) publicFields.account = account
  const secretFields: Record<string, string> = Object.create(null)
  if (command.secretStdin) {
    secretFields[secretFieldNames[0]] = await readVaultItemStdin()
  } else {
    const promptSecret = requirePromptSecret(deps, command.compatibilityAlias === PORKBUN_OPS_COMPATIBILITY_ALIAS ? "Porkbun ops credential entry" : "Vault item secret entry")
    for (const field of secretFieldNames) {
      const normalized = normalizeVaultItemFieldName(field)
      const value = await promptSecret(vaultItemTemplatePromptLabel(command, normalized, account))
      secretFields[normalized] = requireVaultItemSecret(value, vaultItemSecretValidationLabel(command, normalized))
    }
  }
  const payload: VaultItemSecretPayload = {
    schemaVersion: 1,
    updatedAt: providerCliNow(deps).toISOString(),
    publicFields,
    secretFields,
  }
  const progress = createHumanCommandProgress(deps, command.compatibilityAlias === PORKBUN_OPS_COMPATIBILITY_ALIAS ? "vault ops porkbun" : "vault item set")
  try {
    await runCommandProgressPhase(
      progress,
      command.compatibilityAlias === PORKBUN_OPS_COMPATIBILITY_ALIAS ? "storing ordinary vault item" : "storing vault item",
      async () => {
        const store = getCredentialStore(command.agent)
        const data = {
          ...(account ? { username: account } : {}),
          password: JSON.stringify(payload),
          ...(command.note !== undefined
            ? { notes: command.note }
            : command.compatibilityAlias === PORKBUN_OPS_COMPATIBILITY_ALIAS
              ? { notes: "Ordinary vault item written by a deprecated Porkbun compatibility alias. Notes are for human/agent orientation only; workflow bindings live outside this item." }
              : {}),
        }
        try {
          await store.store(command.item, data)
        } catch (error) {
          if (!command.secretStdin) throw error
          // Backend diagnostics can include the submitted payload.
          throw new Error(`Could not confirm the vault write. Run ouro vault status --agent ${command.agent} before retrying.`)
        }
        return command.item
      },
      () => "secret stored",
    )
  } finally {
    progress.end()
  }

  const message = [
    ...vaultItemCompatibilityNotice(command),
    `stored ordinary vault item for ${command.agent}`,
    `item: vault:${command.agent}:${command.item}`,
    ...(account ? [`account: ${account}`] : []),
    `public fields: ${Object.keys(publicFields).length === 0 ? "none" : Object.keys(publicFields).sort().join(", ")}`,
    `secret fields: ${Object.keys(secretFields).sort().join(", ")}`,
    `notes: ${command.note !== undefined || command.compatibilityAlias === PORKBUN_OPS_COMPATIBILITY_ALIAS ? "present" : "absent"}`,
    "secret values were not printed",
  ].join("\n")
  deps.writeStdout(message)
  return message
}

async function executeVaultItemGet(
  command: Extract<VaultCliCommand, { kind: "vault.item.get" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const { agent, item, secretField } = command
  if (deps.isTTY || !deps.writePipe) {
    throw Object.assign(new Error(`A vault value goes only to a pipe, never to a terminal or file. Run: ${vaultItemPipeline(command)}`), { code: "private-protocol-required" })
  }
  if (!ordinaryItemPath(item)) {
    throw Object.assign(new Error("This path is reserved or invalid, not an ordinary item. Find an ordinary path with ouro vault item list."), { code: "vault-item-denied" })
  }
  const refusal = await vaultItemRefusal(agent, deps)
    .catch(() => `the agent's friend records couldn't be read. Check them with ouro friend list --agent ${shellArg(agent)}.`)
  if (refusal) throw Object.assign(new Error(`Nothing was read: ${refusal}`), { code: "vault-item-denied" })

  // Neither a vault exception nor a JSON parser's excerpt can safely go to stderr or the event log.
  let raw: string | undefined
  try {
    const store = getCredentialStore(agent)
    const meta = await store.get(item)
    if (meta?.domain === item) raw = await store.getRawSecret(item, "password")
  } catch {
    throw Object.assign(new Error(`Couldn't read the ordinary item. Check access with ouro vault status --agent ${shellArg(agent)}.`), { code: "vault-read-failed" })
  }
  if (raw === undefined) {
    throw Object.assign(new Error(`Item not found. Check the path with ouro vault item list --agent ${shellArg(agent)}.`), { code: "vault-item-missing" })
  }
  let record: unknown
  try {
    record = JSON.parse(raw)
  } catch {
    record = raw
  }
  let value: string
  if (record === null || typeof record !== "object") {
    if (secretField && secretField !== "password") {
      throw Object.assign(new Error("Choose one saved secret field with --secret-field <name>. See ouro vault item get --help."), { code: "vault-item-field" })
    }
    value = raw
  } else {
    if (!isPlainRecord(record) || record.schemaVersion !== 1 || !isPlainRecord(record.secretFields)) {
      throw Object.assign(new Error("Unsupported ordinary item format. Check the item with its vault client."), { code: "vault-item-format" })
    }
    const fields = Object.entries(record.secretFields)
    const selected = secretField ? fields.find(([name]) => name === secretField) : fields.length === 1 ? fields[0] : undefined
    if (!selected) {
      throw Object.assign(new Error("Choose one saved secret field with --secret-field <name>. See ouro vault item get --help."), { code: "vault-item-field" })
    }
    if (typeof selected[1] !== "string" || !selected[1].trim()) {
      throw Object.assign(new Error("Unsupported ordinary item format. Check the item with its vault client."), { code: "vault-item-format" })
    }
    value = selected[1]
  }
  try {
    await deps.writePipe(value)
  } catch {
    throw Object.assign(new Error("Couldn't write the value to the pipe. Check the receiving command before retrying."), { code: "vault-pipe-failed" })
  }
  return ""
}

async function executeVaultItemStatus(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.item.status" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    const message = "SerpentGuide has no persistent credential vault. Vault items belong in the owning agent vault."
    deps.writeStdout(message)
    return message
  }
  const store = getCredentialStore(command.agent)
  const account = porkbunAccountForCompatibility(command)
  const meta = await store.get(command.item)
  const lines = [
    ...vaultItemCompatibilityNotice(command),
    `agent: ${command.agent}`,
    `${command.compatibilityAlias ? "ordinary vault item" : "item"}: vault:${command.agent}:${command.item}`,
    `status: ${meta ? "present" : "missing"}`,
  ]
  if (meta?.username) lines.push(account ? `account: ${meta.username}` : `username: ${meta.username}`)
  if (meta?.notes) lines.push("notes: present")
  lines.push("secret values were not printed")
  if (meta && !command.compatibilityAlias && ordinaryItemPath(command.item)) {
    lines.push(`For a supported item, to pipe one value: ${vaultItemPipeline(command)}`, "Plain passwords cannot be JSON objects or arrays; those are read as structured records.", "For multiple fields, add --secret-field <name> before the pipe.")
  }
  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

async function executeVaultItemList(
  command: Extract<ResolvedOuroCliCommand, { kind: "vault.item.list" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    const message = "SerpentGuide has no persistent credential vault. Vault items belong in the owning agent vault."
    deps.writeStdout(message)
    return message
  }
  const store = getCredentialStore(command.agent)
  const prefix = command.prefix
  const items = (await store.list())
    .filter((item) => !prefix || item.domain.startsWith(prefix.endsWith("/") ? prefix : `${prefix}/`))
    .map((item) => item.domain)
    .sort()
  const lines = [
    ...vaultItemCompatibilityNotice(command),
    `agent: ${command.agent}`,
    ...(prefix ? [`prefix: ${prefix}`] : []),
    `items: ${items.length === 0 ? "none stored" : items.join(", ")}`,
    "secret values were not printed",
  ]
  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

function resolveWorkflowFilePath(filePath: string, deps: OuroCliDeps): string {
  return path.isAbsolute(filePath)
    ? filePath
    : path.resolve(deps.getRepoCwd?.() ?? process.cwd(), filePath)
}

function extractDnsBackupRecords(input: unknown): Array<import("./dns-workflow").DnsRecord> {
  const value = input as {
    records?: Array<import("./dns-workflow").DnsRecord>
    backup?: { records?: Array<import("./dns-workflow").DnsRecord> }
    plan?: { backup?: { records?: Array<import("./dns-workflow").DnsRecord> } }
  }
  const records = value.plan?.backup?.records ?? value.backup?.records ?? value.records
  if (!Array.isArray(records)) throw new Error("dns rollback backup does not contain records")
  return records
}

async function executeDnsWorkflow(
  command: Extract<ResolvedOuroCliCommand, { kind: "dns.workflow" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const workflow = await import("./dns-workflow")
  const bindingPath = resolveWorkflowFilePath(command.bindingPath, deps)
  const binding = workflow.loadDnsWorkflowBinding(JSON.parse(fs.readFileSync(bindingPath, "utf-8")))
  const store = getCredentialStore(command.agent)
  const reader = {
    readSecretField: async (item: string, field: string): Promise<string> => {
      const raw = await store.getRawSecret(item, "password")
      const payload = parseVaultJson(raw, item) as { secretFields?: Record<string, unknown> } & Record<string, unknown>
      const value = [payload.secretFields?.[field], payload[field]]
        .find((candidate): candidate is string => typeof candidate === "string" && candidate.trim() !== "")
      if (!value) {
        throw new Error(`vault item ${item} is missing required secret field ${field}`)
      }
      return value
    },
  }
  const secrets = await workflow.resolveDnsWorkflowSecrets(binding, reader)
  const driver = workflow.createPorkbunDnsDriver({ fetchImpl: deps.fetchImpl ?? fetch })
  if (command.action === "certificate") {
    if (!binding.certificate) throw new Error("DNS workflow binding does not define a certificate")
    if (binding.certificate.source !== "porkbun-ssl") {
      throw new Error(`DNS workflow certificate source ${binding.certificate.source} is not implemented`)
    }
    const certificate = await driver.retrieveCertificate({ domain: binding.domain, secrets })
    const payload: VaultItemSecretPayload = {
      schemaVersion: 1,
      updatedAt: providerCliNow(deps).toISOString(),
      publicFields: {
        domain: binding.domain,
        host: binding.certificate.host,
        source: binding.certificate.source,
      },
      secretFields: certificate,
    }
    await store.store(binding.certificate.storeItem, {
      username: binding.certificate.host,
      password: JSON.stringify(payload),
      notes: "TLS certificate bundle retrieved by DNS workflow. Notes are for human/agent orientation only; workflow bindings and deploy config remain the machine contract.",
    })
    const artifactPayload = workflow.redactDnsWorkflowArtifact({
      action: command.action,
      binding,
      certificate: {
        host: binding.certificate.host,
        storeItem: binding.certificate.storeItem,
        ...certificate,
      },
    })
    if (command.outputPath) {
      const outputPath = resolveWorkflowFilePath(command.outputPath, deps)
      fs.mkdirSync(path.dirname(outputPath), { recursive: true })
      fs.writeFileSync(outputPath, `${JSON.stringify(artifactPayload, null, 2)}\n`, "utf-8")
    }
    const message = [
      `dns certificate for ${binding.domain}`,
      `driver: ${binding.driver}`,
      `credential item: vault:${command.agent}:${binding.credentialItem}`,
      `certificate item: vault:${command.agent}:${binding.certificate.storeItem}`,
      command.outputPath ? `artifact: ${command.outputPath}` : "artifact: not written",
      "secret values were not printed",
    ].join("\n")
    deps.writeStdout(message)
    return message
  }
  const currentRecords = await driver.retrieveRecords({ domain: binding.domain, secrets })
  let plan: ReturnType<typeof workflow.planDnsWorkflow>
  if (command.action === "rollback") {
    const backupPath = command.backupPath as string
    plan = workflow.planDnsRollback({
      binding,
      currentRecords,
      backupRecords: extractDnsBackupRecords(
        JSON.parse(fs.readFileSync(resolveWorkflowFilePath(backupPath, deps), "utf-8")),
      ),
    })
  } else {
    plan = workflow.planDnsWorkflow({ binding, currentRecords })
  }
  const applied = command.action === "apply" || command.action === "rollback"
    ? await workflow.applyDnsWorkflowPlan({ driver, domain: binding.domain, secrets, plan })
    : []
  const payload = workflow.redactDnsWorkflowArtifact({
    action: command.action,
    binding,
    plan,
    applied,
  })
  if (command.outputPath) {
    const outputPath = resolveWorkflowFilePath(command.outputPath, deps)
    fs.mkdirSync(path.dirname(outputPath), { recursive: true })
    fs.writeFileSync(outputPath, `${JSON.stringify(payload, null, 2)}\n`, "utf-8")
  }
  const changed = plan.changes.length
  const preserved = plan.preservedRecords.length
  const message = [
    `dns ${command.action} for ${binding.domain}`,
    `driver: ${binding.driver}`,
    `credential item: vault:${command.agent}:${binding.credentialItem}`,
    `changes: ${changed}`,
    ...(applied.length > 0 ? [`applied: ${applied.length}`] : []),
    `preserved records: ${preserved}`,
    command.outputPath ? `artifact: ${command.outputPath}` : "artifact: not written",
    "secret values were not printed",
  ].join("\n")
  deps.writeStdout(message)
  return message
}

/** A step that has to prompt the person, run where there is no terminal: the `needs-terminal` error the cards name. */
function needsTerminal(message: string): Error {
  return Object.assign(new Error(message), { code: "needs-terminal" })
}

function requirePromptSecret(deps: OuroCliDeps, purpose: string): (question: string) => Promise<string> {
  if (deps.promptSecret) return deps.promptSecret
  throw needsTerminal(`${purpose} requires an interactive terminal so the secret can be hidden.`)
}

function requirePromptInput(deps: OuroCliDeps, purpose: string): (question: string) => Promise<string> {
  if (deps.promptInput) return deps.promptInput
  throw needsTerminal(`${purpose} requires an interactive terminal.`)
}

function parseOptionalPort(value: string, fallback: number, label: string): number {
  const trimmed = value.trim()
  if (!trimmed) return fallback
  const parsed = Number(trimmed)
  if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
    throw new Error(`${label} must be an integer between 1 and 65535`)
  }
  return parsed
}

function parseOptionalPositiveInteger(value: string, fallback: number, label: string): number {
  const trimmed = value.trim()
  if (!trimmed) return fallback
  const parsed = Number(trimmed)
  if (!Number.isInteger(parsed) || parsed < 1) {
    throw new Error(`${label} must be a positive integer`)
  }
  return parsed
}

function normalizeWebhookPath(value: string, fallback: string): string {
  const trimmed = value.trim()
  if (!trimmed) return fallback
  return trimmed.startsWith("/") ? trimmed : `/${trimmed}`
}

function enableAgentSense(agent: string, sense: "bluebubbles" | "teams" | "mail" | "voice" | "a2a" | "telegram", deps: OuroCliDeps): void {
  const { configPath } = readAgentConfigForAgent(agent, deps.bundlesRoot)
  const raw = JSON.parse(fs.readFileSync(configPath, "utf-8")) as Record<string, unknown>
  const senses = raw.senses && typeof raw.senses === "object" && !Array.isArray(raw.senses)
    ? raw.senses as Record<string, unknown>
    : {}
  const existing = senses[sense] && typeof senses[sense] === "object" && !Array.isArray(senses[sense])
    ? senses[sense] as Record<string, unknown>
    : {}
  raw.senses = {
    ...senses,
    cli: senses.cli ?? { enabled: true },
    teams: senses.teams ?? { enabled: false },
    bluebubbles: senses.bluebubbles ?? { enabled: false },
    mail: senses.mail ?? { enabled: false },
    voice: senses.voice ?? { enabled: false },
    a2a: senses.a2a ?? { enabled: false },
    telegram: senses.telegram ?? { enabled: false },
    [sense]: { ...existing, enabled: true },
  }
  fs.writeFileSync(configPath, `${JSON.stringify(raw, null, 2)}\n`, "utf-8")
}

/** Record `senses.bluebubbles.hostUsername` in agent.json, leaving the enabled flag as it is. */
function declareBlueBubblesHost(agent: string, hostUsername: string, deps: OuroCliDeps): void {
  // readAgentConfigForAgent has already validated senses (an object when present).
  const { configPath } = readAgentConfigForAgent(agent, deps.bundlesRoot)
  const raw = JSON.parse(fs.readFileSync(configPath, "utf-8")) as { senses?: Record<string, Record<string, unknown> | boolean | undefined> }
  const senses = raw.senses ?? {}
  const current = typeof senses.bluebubbles === "object" ? senses.bluebubbles : { enabled: senses.bluebubbles ?? false }
  raw.senses = { ...senses, bluebubbles: { ...current, hostUsername } }
  fs.writeFileSync(configPath, `${JSON.stringify(raw, null, 2)}\n`, "utf-8")
}

const CONNECT_MENU_PROMPT = "Choose [1-9] or type a name: "

function connectMenuIsTTY(deps: OuroCliDeps): boolean {
  return deps.isTTY ?? process.stdout.isTTY === true
}

function readConnectBaySenseFlags(agent: string, deps: OuroCliDeps): {
  teamsEnabled: boolean
  blueBubblesEnabled: boolean
  mailEnabled: boolean
  voiceEnabled: boolean
  a2aEnabled: boolean
  workbenchEnabled: boolean
  workbenchMcpCommand: string | null
  workbenchHasStaleBundleEntry: boolean
} {
  const configPath = path.join(providerCliAgentRoot({ agent }, deps), "agent.json")
  const parsed = JSON.parse(fs.readFileSync(configPath, "utf-8")) as {
    senses?: {
      teams?: { enabled?: boolean }
      bluebubbles?: { enabled?: boolean }
      mail?: { enabled?: boolean }
      voice?: { enabled?: boolean }
      a2a?: { enabled?: boolean }
      workbench?: { enabled?: boolean }
    }
    mcpServers?: Record<string, { command?: unknown }>
  }
  const senses = parsed.senses && typeof parsed.senses === "object" && !Array.isArray(parsed.senses)
    ? parsed.senses
    : undefined
  const mcpServers = parsed.mcpServers && typeof parsed.mcpServers === "object" && !Array.isArray(parsed.mcpServers)
    ? parsed.mcpServers
    : undefined
  const workbenchCommand = mcpServers?.ouro_workbench?.command
  const workbenchEnabled = senses?.workbench?.enabled === true
  const workbenchMcpCommand = typeof workbenchCommand === "string" && workbenchCommand.trim().length > 0
    ? workbenchCommand
    : null
  return {
    teamsEnabled: senses?.teams?.enabled === true,
    blueBubblesEnabled: senses?.bluebubbles?.enabled === true,
    mailEnabled: senses?.mail?.enabled === true,
    voiceEnabled: senses?.voice?.enabled === true,
    a2aEnabled: senses?.a2a?.enabled === true,
    workbenchEnabled,
    workbenchMcpCommand,
    workbenchHasStaleBundleEntry: hasStaleWorkbenchBundleEntry(senses, mcpServers),
  }
}

function defaultWorkbenchMcpCandidates(deps: OuroCliDeps): string[] {
  const homeDir = deps.homeDir ?? os.homedir()
  return [
    path.join(homeDir, "Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP"),
    path.join("/Applications", "Ouro Workbench.app", "Contents", "MacOS", "OuroWorkbenchMCP"),
  ]
}

function cliPathExists(deps: OuroCliDeps, filePath: string | null | undefined): boolean {
  return !!filePath && (deps.existsSync ?? fs.existsSync)(filePath)
}

function findInstalledWorkbenchMcp(deps: OuroCliDeps, preferred?: string | null): string | null {
  const candidates = [
    ...(preferred ? [preferred] : []),
    ...defaultWorkbenchMcpCandidates(deps),
  ]
  return candidates.find((candidate) => cliPathExists(deps, candidate)) ?? null
}

/**
 * Resolve the `--workbench-mcp [<path>]` flag into a per-turn runtime MCP
 * override for the `ouro mcp-serve` bridge, or null when the flag is absent /
 * unresolvable.
 *
 * - `undefined` (flag not passed) → null (no runtime injection).
 * - `true` (bare opt-in) → self-discover the installed OuroWorkbenchMCP.
 * - a string path → use it if it exists, otherwise fall back to discovery
 *   (treating the string as the preferred candidate).
 *
 * Returns the command plus the exact Workbench runtime coordinates needed by
 * the daemon-spawned MCP process, without writing them to agent.json.
 */
export function resolveWorkbenchRuntimeMcp(
  flag: string | true | undefined,
  deps: OuroCliDeps,
  environment: Record<string, string | undefined> = process.env,
): RuntimeMcpServers | null {
  if (flag === undefined) return null
  const preferred = typeof flag === "string" ? flag : null
  const command = findInstalledWorkbenchMcp(deps, preferred)
  if (!command) return null
  const keys = [
    "BUN_BIN",
    "CMUX_BUNDLED_CLI_PATH",
    "CMUX_SOCKET_PATH",
    "CMUX_SOCKET_CAPABILITY",
  ] as const
  const env = Object.fromEntries(keys.map((key) => [key, environment[key]?.trim()]))
  if (Object.values(env).some((value) => !value)) return null
  return { ouro_workbench: { command, args: [], env: env as Record<string, string> } }
}

export async function resolveFrontendFriendId(input: {
  agent: string
  explicitFriendId?: string
  bundlesRoot?: string
  ownerUsername?: string | null
  store?: FriendStore
}): Promise<string> {
  if (!/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(input.agent)) throw new Error("frontend requires a safe agent name")
  const agentRoot = path.join(input.bundlesRoot ?? getAgentBundlesRoot(), `${input.agent}.ouro`)
  if (!input.store) readAgentConfigForAgent(input.agent, input.bundlesRoot)
  const { FileFriendStore, FriendResolver, machineOwnerUsername } = await import("@ouro.bot/friends")
  const store = input.store ?? new FileFriendStore(path.join(agentRoot, "friends"))
  if (input.explicitFriendId) {
    const existing = await store.get(input.explicitFriendId)
    if (!existing) throw new Error(`friend not found: ${input.explicitFriendId}`)
    return existing.id
  }
  const ownerUsername = input.ownerUsername === undefined ? machineOwnerUsername() : input.ownerUsername
  if (!ownerUsername) throw new Error("local machine owner identity is unavailable")
  return (await new FriendResolver(store, {
    provider: "local",
    externalId: ownerUsername,
    displayName: ownerUsername,
    channel: "mcp",
  }).resolve()).friend.id
}

function removeWorkbenchMcpRegistration(agent: string, deps: OuroCliDeps): boolean {
  const { configPath } = readAgentConfigForAgent(agent, deps.bundlesRoot)
  const nextRaw = JSON.parse(fs.readFileSync(configPath, "utf-8")) as Record<string, unknown>
  let changed = false

  const mcpServers = nextRaw.mcpServers && typeof nextRaw.mcpServers === "object" && !Array.isArray(nextRaw.mcpServers)
    ? nextRaw.mcpServers as Record<string, unknown>
    : null
  if (mcpServers && "ouro_workbench" in mcpServers) {
    delete mcpServers.ouro_workbench
    nextRaw.mcpServers = mcpServers
    changed = true
  }

  const senses = nextRaw.senses && typeof nextRaw.senses === "object" && !Array.isArray(nextRaw.senses)
    ? nextRaw.senses as Record<string, unknown>
    : null
  if (senses && "workbench" in senses) {
    delete senses.workbench
    nextRaw.senses = senses
    changed = true
  }

  if (changed) {
    fs.writeFileSync(configPath, `${JSON.stringify(nextRaw, null, 2)}\n`, "utf-8")
  }
  return changed
}

async function buildConnectMenu(
  agent: string,
  deps: OuroCliDeps,
  onProgress?: (message: string) => void,
): Promise<string> {
  const bundlesRoot = path.dirname(providerCliAgentRoot({ agent }, deps))
  let providerHealth: Awaited<ReturnType<typeof checkAgentProviderHealth>> | undefined
  try {
    onProgress?.("checking selected providers")
    providerHealth = await checkAgentProviderHealth(agent, bundlesRoot, deps, onProgress, {
      providerPingOptions: CONNECT_PROVIDER_ORIENTATION_PING_OPTIONS,
      recordReadiness: false,
    })
  } catch (error) {
    providerHealth = {
      ok: false,
      error: error instanceof Error ? error.message : String(error),
      fix: `Run 'ouro auth verify --agent ${agent}' to inspect provider health.`,
    }
  }
  const providerVisibility = buildAgentProviderVisibility({
    agentName: agent,
    agentRoot: providerCliAgentRoot({ agent }, deps),
    homeDir: providerCliHomeDir(deps),
  })
  const providerSummary = summarizeProvidersForConnect(agent, providerVisibility, providerHealth)

  onProgress?.("loading portable settings")
  const runtimeConfig = await refreshRuntimeCredentialConfig(agent, { preserveCachedOnFailure: true })
  onProgress?.("loading this machine's settings")
  const machineRuntime = await refreshMachineRuntimeCredentialConfig(agent, currentMachineId(deps), { preserveCachedOnFailure: true })
  const {
    teamsEnabled,
    blueBubblesEnabled,
    mailEnabled,
    voiceEnabled,
    a2aEnabled,
    workbenchMcpCommand,
    workbenchHasStaleBundleEntry,
  } = readConnectBaySenseFlags(agent, deps)
  const perplexityApiKey = runtimeConfig.ok
    ? readRuntimeConfigString(runtimeConfig.config, "integrations.perplexityApiKey")
    : null
  const embeddingsApiKey = runtimeConfig.ok
    ? readRuntimeConfigString(runtimeConfig.config, "integrations.openaiEmbeddingsApiKey")
    : null
  const elevenLabsApiKey = runtimeConfig.ok
    ? readRuntimeConfigString(runtimeConfig.config, "integrations.elevenLabsApiKey")
    : null
  const elevenLabsVoiceId = runtimeConfig.ok
    ? readRuntimeConfigString(runtimeConfig.config, "integrations.elevenLabsVoiceId")
      ?? readRuntimeConfigString(runtimeConfig.config, "voice.elevenLabsVoiceId")
    : null
  const voiceConversationEngine = machineRuntime.ok || runtimeConfig.ok
    ? (
        (machineRuntime.ok
          ? readRuntimeConfigString(machineRuntime.config, "voice.twilioConversationEngine")
            ?? readRuntimeConfigString(machineRuntime.config, "voice.conversationEngine")
          : null)
        ?? (runtimeConfig.ok
          ? readRuntimeConfigString(runtimeConfig.config, "voice.twilioConversationEngine")
            ?? readRuntimeConfigString(runtimeConfig.config, "voice.conversationEngine")
          : null)
        ?? "cascade"
      ).toLowerCase()
    : "cascade"
  const openAIRealtimeApiKey = runtimeConfig.ok
    ? readRuntimeConfigString(runtimeConfig.config, "voice.openaiRealtimeApiKey")
      ?? readRuntimeConfigString(runtimeConfig.config, "integrations.openaiApiKey")
      ?? readRuntimeConfigString(runtimeConfig.config, "integrations.openaiEmbeddingsApiKey")
    : null
  const openAISipProjectId = runtimeConfig.ok || machineRuntime.ok
    ? (runtimeConfig.ok ? readRuntimeConfigString(runtimeConfig.config, "voice.openaiSipProjectId") : null)
      ?? (machineRuntime.ok ? readRuntimeConfigString(machineRuntime.config, "voice.openaiSipProjectId") : null)
    : null
  const openAISipWebhookSecret = runtimeConfig.ok || machineRuntime.ok
    ? (runtimeConfig.ok ? readRuntimeConfigString(runtimeConfig.config, "voice.openaiSipWebhookSecret") : null)
      ?? (machineRuntime.ok ? readRuntimeConfigString(machineRuntime.config, "voice.openaiSipWebhookSecret") : null)
    : null
  const openAISipAllowUnsignedWebhooks = runtimeConfig.ok || machineRuntime.ok
    ? (runtimeConfig.ok ? readRuntimeConfigBoolean(runtimeConfig.config, "voice.openaiSipAllowUnsignedWebhooks") : null)
      ?? (machineRuntime.ok ? readRuntimeConfigBoolean(machineRuntime.config, "voice.openaiSipAllowUnsignedWebhooks") : null)
      ?? false
    : false
  const twilioPublicUrl = machineRuntime.ok
    ? readRuntimeConfigString(machineRuntime.config, "voice.twilioPublicUrl")
    : null
  const twilioTransportMode = machineRuntime.ok
    ? readRuntimeConfigString(machineRuntime.config, "voice.twilioTransportMode")
    : null
  const shouldVerifyPerplexity = runtimeConfig.ok && !!perplexityApiKey
  const shouldVerifyEmbeddings = runtimeConfig.ok && !!embeddingsApiKey
  let perplexityVerification: Awaited<ReturnType<typeof verifyPerplexityCapability>> | undefined
  let embeddingsVerification: Awaited<ReturnType<typeof verifyEmbeddingsCapability>> | undefined
  if (shouldVerifyPerplexity && shouldVerifyEmbeddings) {
    onProgress?.("verifying Perplexity search and embeddings")
    ;[perplexityVerification, embeddingsVerification] = await Promise.all([
      verifyPerplexityCapability(perplexityApiKey!),
      verifyEmbeddingsCapability(embeddingsApiKey!),
    ])
  } else if (shouldVerifyPerplexity) {
    onProgress?.("verifying Perplexity search")
    perplexityVerification = await verifyPerplexityCapability(perplexityApiKey!)
  } else if (shouldVerifyEmbeddings) {
    onProgress?.("verifying embeddings")
    embeddingsVerification = await verifyEmbeddingsCapability(embeddingsApiKey!)
  }

  let perplexityStatus: ConnectMenuEntry["status"]
  let perplexityDetailLines: string[]
  if (!runtimeConfig.ok) {
    perplexityStatus = runtimeConfigReadStatus(runtimeConfig)
    perplexityDetailLines = []
  } else if (!perplexityApiKey) {
    perplexityStatus = "missing"
    perplexityDetailLines = ["no API key saved yet"]
  } else {
    perplexityStatus = perplexityVerification?.ok ? "ready" : "needs attention"
    perplexityDetailLines = [
      perplexityVerification?.ok
        ? "verified live just now"
        : `live check failed: ${perplexityVerification!.summary}`,
    ]
  }

  let embeddingsStatus: ConnectMenuEntry["status"]
  let embeddingsDetailLines: string[]
  if (!runtimeConfig.ok) {
    embeddingsStatus = runtimeConfigReadStatus(runtimeConfig)
    embeddingsDetailLines = []
  } else if (!embeddingsApiKey) {
    embeddingsStatus = "missing"
    embeddingsDetailLines = ["no API key saved yet"]
  } else {
    embeddingsStatus = embeddingsVerification?.ok ? "ready" : "needs attention"
    embeddingsDetailLines = [
      embeddingsVerification?.ok
        ? "verified live just now"
        : `live check failed: ${embeddingsVerification!.summary}`,
    ]
  }

  const teamsStatus = runtimeConfig.ok
    ? hasRuntimeConfigValue(runtimeConfig.config, "teams.clientId")
      && hasRuntimeConfigValue(runtimeConfig.config, "teams.clientSecret")
      && hasRuntimeConfigValue(runtimeConfig.config, "teams.tenantId")
      && teamsEnabled
      ? "ready"
      : "missing"
    : runtimeConfigReadStatus(runtimeConfig)
  const blueBubblesStatus = machineRuntime.ok
    ? hasRuntimeConfigValue(machineRuntime.config, "bluebubbles.serverUrl")
      && hasRuntimeConfigValue(machineRuntime.config, "bluebubbles.password")
      && blueBubblesEnabled
      ? "attached"
      : "not attached"
    : machineRuntimeReadStatus(machineRuntime)
  /* v8 ignore start -- connect-menu voice readiness mirrors the dedicated voice resolver; exact provider/config permutations are covered in voice runtime tests @preserve */
  const voiceStatus = runtimeConfig.ok
    ? machineRuntime.ok
      ? (voiceConversationEngine === "openai-sip"
        ? openAIRealtimeApiKey
          && openAISipProjectId
          && (openAISipWebhookSecret || openAISipAllowUnsignedWebhooks)
          && twilioPublicUrl
          && voiceEnabled
        : voiceConversationEngine === "openai-realtime"
          ? openAIRealtimeApiKey
            && hasRuntimeConfigValue(machineRuntime.config, "voice.twilioPublicUrl")
            && twilioTransportMode === "media-stream"
            && voiceEnabled
          : elevenLabsApiKey
            && elevenLabsVoiceId
            && hasRuntimeConfigValue(machineRuntime.config, "voice.whisperCliPath")
            && hasRuntimeConfigValue(machineRuntime.config, "voice.whisperModelPath")
            && voiceEnabled)
        ? "attached"
        : "not attached"
      : machineRuntimeReadStatus(machineRuntime)
    : runtimeConfigReadStatus(runtimeConfig)
  /* v8 ignore stop */
  const mailroomConfig = runtimeConfig.ok && runtimeConfig.config.mailroom && typeof runtimeConfig.config.mailroom === "object" && !Array.isArray(runtimeConfig.config.mailroom)
    ? runtimeConfig.config.mailroom as Record<string, unknown>
    : {}
  const mailPrivateKeys = mailroomConfig.privateKeys
  const hasMailPrivateKeys = !!mailPrivateKeys && typeof mailPrivateKeys === "object" && !Array.isArray(mailPrivateKeys) && Object.values(mailPrivateKeys).some((value) => typeof value === "string" && value.trim().length > 0)
  const mailStatus = runtimeConfig.ok
    ? hasRuntimeConfigValue(runtimeConfig.config, "mailroom.mailboxAddress")
      && hasMailPrivateKeys
      && mailEnabled
      ? "ready"
      : "missing"
    : runtimeConfigReadStatus(runtimeConfig)
  const a2aStatus = a2aEnabled ? "ready" : "missing"
  const installedWorkbenchMcp = findInstalledWorkbenchMcp(deps, workbenchMcpCommand)
  const workbenchStatus: ConnectMenuEntry["status"] = installedWorkbenchMcp
    ? workbenchHasStaleBundleEntry ? "needs attention" : "ready"
    : "missing"
  const workbenchDetailLines = [
    installedWorkbenchMcp
      ? `OuroWorkbenchMCP found: ${installedWorkbenchMcp}`
      : "OuroWorkbenchMCP not found in ~/Applications or /Applications",
    workbenchHasStaleBundleEntry
      ? "stale bundle entry detected: remove senses.workbench and mcpServers.ouro_workbench; Workbench tools are injected at runtime instead"
      : "bundle state: clean; no senses.workbench or mcpServers.ouro_workbench entry required",
    installedWorkbenchMcp
      ? "boss runtime injection: when the Workbench app launches this agent it injects ouro_workbench per-turn; an agent.json entry is not required."
      : "boss runtime injection: install Ouro Workbench.app so the app can inject ouro_workbench per-turn when it launches this agent as boss (no agent.json entry required).",
  ]

  const entries: ConnectMenuEntry[] = [
    {
      option: "1",
      name: "Providers",
      section: "Providers",
      status: providerSummary.status,
      detailLines: providerSummary.detailLines,
      laneSummaries: providerSummary.laneSummaries,
      nextAction: providerSummary.nextAction,
      nextNote: providerSummary.nextNote,
    },
    {
      option: "2",
      name: "Perplexity search",
      section: "Portable",
      status: perplexityStatus,
      description: "Web search via Perplexity.",
      detailLines: perplexityDetailLines,
      nextAction: connectEntryNeedsAttention({
        option: "2",
        name: "Perplexity search",
        section: "Portable",
        status: perplexityStatus,
      }) ? `ouro connect perplexity --agent ${agent}` : undefined,
    },
    {
      option: "3",
      name: "Embeddings",
      section: "Portable",
      status: embeddingsStatus,
      description: "Note search and diary consultation.",
      detailLines: embeddingsDetailLines,
      nextAction: connectEntryNeedsAttention({
        option: "3",
        name: "Embeddings",
        section: "Portable",
        status: embeddingsStatus,
      }) ? `ouro connect embeddings --agent ${agent}` : undefined,
    },
    {
      option: "4",
      name: "Teams",
      section: "Portable",
      status: teamsStatus,
      description: "Microsoft Teams sense credentials.",
      nextAction: connectEntryNeedsAttention({
        option: "4",
        name: "Teams",
        section: "Portable",
        status: teamsStatus,
      }) ? `ouro connect teams --agent ${agent}` : undefined,
    },
    {
      option: "5",
      name: "BlueBubbles iMessage",
      section: "This machine",
      status: blueBubblesStatus,
      description: "Local Mac Messages bridge.",
      nextAction: connectEntryNeedsAttention({
        option: "5",
        name: "BlueBubbles iMessage",
        section: "This machine",
        status: blueBubblesStatus,
      }) ? `ouro connect bluebubbles --agent ${agent}` : undefined,
    },
    {
      option: "6",
      name: "Agent Mail",
      section: "Portable",
      status: mailStatus,
      description: "Vault-coupled Mailroom mailbox for the agent's own mail.",
      nextAction: connectEntryNeedsAttention({
        option: "6",
        name: "Agent Mail",
        section: "Portable",
        status: mailStatus,
      }) ? `ouro connect mail --agent ${agent}` : undefined,
    },
    {
      option: "7",
      name: "Voice",
      section: "This machine",
      status: voiceStatus,
      description: "Conversational audio through the first-class Voice sense.",
      /* v8 ignore start -- status detail copy follows the same voice readiness matrix as voiceStatus above @preserve */
      detailLines: runtimeConfig.ok && machineRuntime.ok
        ? voiceConversationEngine === "openai-sip"
          ? [
              openAIRealtimeApiKey ? "OpenAI Realtime API key available in portable runtime config" : "missing voice.openaiRealtimeApiKey",
              openAISipProjectId ? "OpenAI SIP project id saved" : "missing voice.openaiSipProjectId",
              openAISipWebhookSecret || openAISipAllowUnsignedWebhooks ? "OpenAI SIP webhook verification configured" : "missing voice.openaiSipWebhookSecret",
              twilioPublicUrl ? "Twilio public Voice URL saved for this machine" : "missing voice.twilioPublicUrl",
            ]
          : voiceConversationEngine === "openai-realtime"
            ? [
                openAIRealtimeApiKey ? "OpenAI Realtime API key available in portable runtime config" : "missing voice.openaiRealtimeApiKey",
                hasRuntimeConfigValue(machineRuntime.config, "voice.twilioPublicUrl") ? "Twilio public Voice URL saved for this machine" : "missing voice.twilioPublicUrl",
                twilioTransportMode === "media-stream" ? "Twilio media-stream transport selected" : "missing voice.twilioTransportMode=media-stream",
              ]
            : [
                elevenLabsApiKey ? "ElevenLabs API key saved in portable runtime config" : "missing integrations.elevenLabsApiKey",
                elevenLabsVoiceId ? "ElevenLabs voice ID saved in portable runtime config" : "missing integrations.elevenLabsVoiceId",
                hasRuntimeConfigValue(machineRuntime.config, "voice.whisperCliPath") ? "Whisper.cpp CLI path saved for this machine" : "missing voice.whisperCliPath",
                hasRuntimeConfigValue(machineRuntime.config, "voice.whisperModelPath") ? "Whisper.cpp model path saved for this machine" : "missing voice.whisperModelPath",
              ]
        : [],
      /* v8 ignore stop */
      nextAction: connectEntryNeedsAttention({
        option: "7",
        name: "Voice",
        section: "This machine",
        status: voiceStatus,
      }) ? `ouro connect voice --agent ${agent}` : undefined,
    },
    {
      option: "8",
      name: "A2A",
      section: "Portable",
      status: a2aStatus,
      description: "Agent-to-agent sense endpoint and peer onboarding.",
      detailLines: a2aEnabled ? ["enabled in agent.json"] : ["not enabled in agent.json"],
      nextAction: connectEntryNeedsAttention({
        option: "8",
        name: "A2A",
        section: "Portable",
        status: a2aStatus,
      }) ? `ouro connect a2a --agent ${agent}` : undefined,
    },
    {
      option: "9",
      name: "Ouro Workbench",
      section: "This machine",
      status: workbenchStatus,
      description: "Native terminal-agent control room with runtime-injected MCP tools.",
      detailLines: workbenchDetailLines,
      nextAction: connectEntryNeedsAttention({
        option: "9",
        name: "Ouro Workbench",
        section: "This machine",
        status: workbenchStatus,
      }) ? `ouro connect workbench --agent ${agent}` : undefined,
    },
  ]

  const isTTY = connectMenuIsTTY(deps)
  return renderConnectBay(entries, {
    agent,
    isTTY,
    columns: deps.stdoutColumns ?? process.stdout.columns,
    prompt: CONNECT_MENU_PROMPT,
  })
}

async function executeConnectPerplexity(agent: string, deps: OuroCliDeps): Promise<string> {
  if (agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent runtime credentials. Connect Perplexity on the hatchling agent instead.")
  }
  const promptSecret = requirePromptSecret(deps, "Perplexity API key entry")
  writeConnectorIntro(deps, {
    title: "Connect Perplexity",
    subtitle: `${agent} gets portable web search.`,
    summary: "Add one hidden API key, verify it live, and make web search travel with this agent.",
    sections: [
      {
        title: "Unlocks",
        lines: [
          "Portable web search inside Ouro.",
        ],
      },
      {
        title: "What you need",
        lines: [
          "One Perplexity API key.",
          "It stays hidden while you type.",
        ],
      },
      {
        title: "Where it lives",
        lines: [
          `${agent}'s vault runtime/config item.`,
          "It travels with the agent across machines.",
        ],
      },
    ],
    fallbackLines: [
      `Connect Perplexity for ${agent}`,
      "The API key stays hidden while you type.",
      `Ouro stores it in ${agent}'s vault runtime/config item.`,
    ],
  })
  const key = (await promptSecret("Perplexity API key: ")).trim()
  if (!key) throw new Error("Perplexity API key cannot be blank")
  const progress = createHumanCommandProgress(deps, "connect perplexity")
  let stored: Awaited<ReturnType<typeof storeRuntimeConfigKey>>
  let verification: Awaited<ReturnType<typeof verifyPerplexityCapability>>
  let reload: string
  try {
    stored = await runCommandProgressPhase(
      progress,
      "saving Perplexity search",
      () => storeRuntimeConfigKey({
        agent,
        key: "integrations.perplexityApiKey",
        value: key,
        scope: "agent",
        deps,
        onProgress: (message) => progress.updateDetail(message),
      }),
      () => "secret stored",
    )

    progress.startPhase("verifying Perplexity search")
    verification = await verifyPerplexityCapability(key)
    if (!verification.ok) {
      progress.failPhase("verifying Perplexity search", verification.summary)
      progress.end()
      return writeCapabilityAttention(deps, {
        subtitle: `${agent}'s Perplexity key needs another pass.`,
        summary: "Perplexity search was saved, but the live check failed.",
        whatChanged: [
          `Stored: ${stored.itemPath}`,
          `Live check: ${verification.summary}`,
          "secret was not printed",
        ],
        nextMoves: [
          `Rerun ouro connect perplexity --agent ${agent} with a working key.`,
          `Use ouro connect --agent ${agent} to review the rest of the capability bay.`,
        ],
        fallbackLines: [
        `Perplexity key was saved for ${agent}, but the live check failed.`,
        `stored: ${stored.itemPath}`,
        `live check: ${verification.summary}`,
        "secret was not printed",
        "",
        `Next: rerun \`ouro connect perplexity --agent ${agent}\` with a working key.`,
        ],
      })
    }
    progress.completePhase("verifying Perplexity search", verification.summary)

    reload = await runCommandProgressPhase(
      progress,
      `applying change to running ${agent}`,
      () => applyRuntimeChangeToRunningAgent(agent, deps, (message) => progress.updateDetail(message)),
      (result) => result,
    )
  } finally {
    progress.end()
  }
  return writeCapabilityOutcome(deps, {
    subtitle: `${agent}'s search compass is online.`,
    summary: `Perplexity search is ready to travel with ${agent}.`,
    whatChanged: [
      `Capability: Perplexity search`,
      `Stored: ${stored.itemPath}`,
      `Running agent: ${reload}`,
      "secret was not printed",
    ],
    nextMoves: [
      "Ask the agent to search.",
      `Reopen the connections screen with ouro connect --agent ${agent} whenever you want to review capabilities.`,
    ],
    fallbackLines: [
      `Perplexity connected for ${agent}`,
      "capability: Perplexity search",
      `stored: ${stored.itemPath}`,
      `running agent: ${reload}`,
      "secret was not printed",
      "",
      "Next: ask the agent to search.",
    ],
  })
}

async function executeConnectEmbeddings(agent: string, deps: OuroCliDeps): Promise<string> {
  if (agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent runtime credentials. Connect embeddings on the hatchling agent instead.")
  }
  const promptSecret = requirePromptSecret(deps, "OpenAI embeddings API key entry")
  writeConnectorIntro(deps, {
    title: "Connect Embeddings",
    subtitle: `${agent} gets portable note search and diary consultation.`,
    summary: "Add one hidden API key, verify it live, and let semantic note search travel with this agent.",
    sections: [
      {
        title: "Unlocks",
        lines: [
          "Portable note search and diary consultation.",
        ],
      },
      {
        title: "What you need",
        lines: [
          "One OpenAI embeddings API key.",
          "It stays hidden while you type.",
        ],
      },
      {
        title: "Where it lives",
        lines: [
          `${agent}'s vault runtime/config item.`,
          "It travels with the agent across machines.",
        ],
      },
    ],
    fallbackLines: [
      `Connect embeddings for ${agent}`,
      "The API key stays hidden while you type.",
      `Ouro stores it in ${agent}'s vault runtime/config item.`,
    ],
  })
  const key = (await promptSecret("OpenAI embeddings API key: ")).trim()
  if (!key) throw new Error("OpenAI embeddings API key cannot be blank")
  const progress = createHumanCommandProgress(deps, "connect embeddings")
  let stored: Awaited<ReturnType<typeof storeRuntimeConfigKey>>
  let verification: Awaited<ReturnType<typeof verifyEmbeddingsCapability>>
  let reload: string
  try {
    stored = await runCommandProgressPhase(
      progress,
      "saving embeddings",
      () => storeRuntimeConfigKey({
        agent,
        key: "integrations.openaiEmbeddingsApiKey",
        value: key,
        scope: "agent",
        deps,
        onProgress: (message) => progress.updateDetail(message),
      }),
      () => "secret stored",
    )

    progress.startPhase("verifying embeddings")
    verification = await verifyEmbeddingsCapability(key)
    if (!verification.ok) {
      progress.failPhase("verifying embeddings", verification.summary)
      progress.end()
      return writeCapabilityAttention(deps, {
        subtitle: `${agent}'s embeddings key needs another pass.`,
        summary: "Embeddings were saved, but the live check failed.",
        whatChanged: [
          `Stored: ${stored.itemPath}`,
          `Live check: ${verification.summary}`,
          "secret was not printed",
        ],
        nextMoves: [
          `Rerun ouro connect embeddings --agent ${agent} with a working key.`,
          `Use ouro connect --agent ${agent} to review the rest of the connections screen.`,
        ],
        fallbackLines: [
        `Embeddings key was saved for ${agent}, but the live check failed.`,
        `stored: ${stored.itemPath}`,
        `live check: ${verification.summary}`,
        "secret was not printed",
        "",
        `Next: rerun \`ouro connect embeddings --agent ${agent}\` with a working key.`,
        ],
      })
    }
    progress.completePhase("verifying embeddings", verification.summary)

    reload = await runCommandProgressPhase(
      progress,
      `applying change to running ${agent}`,
      () => applyRuntimeChangeToRunningAgent(agent, deps, (message) => progress.updateDetail(message)),
      (result) => result,
    )
  } finally {
    progress.end()
  }
  return writeCapabilityOutcome(deps, {
    subtitle: `${agent}'s embeddings index is online.`,
    summary: `Embeddings are ready to travel with ${agent}.`,
    whatChanged: [
      "Capability: embeddings",
      `Stored: ${stored.itemPath}`,
      `Running agent: ${reload}`,
      "secret was not printed",
    ],
    nextMoves: [
      "Ask the agent to search notes or consult the diary.",
      `Reopen the connections screen with ouro connect --agent ${agent} whenever you want to review capabilities.`,
    ],
    fallbackLines: [
      `Embeddings connected for ${agent}`,
      "capability: embeddings",
      `stored: ${stored.itemPath}`,
      `running agent: ${reload}`,
      "secret was not printed",
      "",
      "Next: ask the agent to search notes or consult the diary.",
    ],
  })
}

async function executeConnectTeams(agent: string, deps: OuroCliDeps): Promise<string> {
  if (agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent runtime credentials. Connect Teams on the hatchling agent instead.")
  }
  const promptInput = requirePromptInput(deps, "Teams setup")
  const promptSecret = requirePromptSecret(deps, "Teams client secret entry")
  writeConnectorIntro(deps, {
    title: "Connect Teams",
    subtitle: `${agent} gets a portable Teams sense.`,
    summary: "Add the app credentials once, keep the secret hidden, and let Teams travel with this agent.",
    sections: [
      {
        title: "Unlocks",
        lines: [
          "Microsoft Teams messages and actions inside Ouro.",
        ],
      },
      {
        title: "What you need",
        lines: [
          "A Teams client ID, client secret, and tenant ID.",
          "The client secret stays hidden while you type.",
        ],
      },
      {
        title: "Where it lives",
        lines: [
          `${agent}'s vault runtime/config item.`,
          "It travels with the agent across machines.",
        ],
      },
    ],
    fallbackLines: [
      `Connect Teams for ${agent}`,
      "The client secret stays hidden while you type.",
      `Ouro stores the setup in ${agent}'s vault runtime/config item.`,
    ],
  })
  const clientId = (await promptInput("Teams client ID: ")).trim()
  if (!clientId) throw new Error("Teams client ID cannot be blank")
  const clientSecret = (await promptSecret("Teams client secret: ")).trim()
  if (!clientSecret) throw new Error("Teams client secret cannot be blank")
  const tenantId = (await promptInput("Teams tenant ID: ")).trim()
  if (!tenantId) throw new Error("Teams tenant ID cannot be blank")
  const managedIdentityClientId = (await promptInput("Teams managed identity client ID [blank to skip]: ")).trim()

  const progress = createHumanCommandProgress(deps, "connect teams")
  let stored: Awaited<ReturnType<typeof storeRuntimeConfigKeys>>
  try {
    stored = await runCommandProgressPhase(
      progress,
      "saving Teams setup",
      () => storeRuntimeConfigKeys({
        agent,
        entries: [
          { key: "teams.clientId", value: clientId },
          { key: "teams.clientSecret", value: clientSecret },
          { key: "teams.tenantId", value: tenantId },
          ...(managedIdentityClientId ? [{ key: "teams.managedIdentityClientId", value: managedIdentityClientId }] : []),
        ],
        scope: "agent",
        deps,
        onProgress: (message) => progress.updateDetail(message),
      }),
      () => "secret stored",
    )
    progress.updateDetail("enabling Teams in agent.json")
    enableAgentSense(agent, "teams", deps)
  } finally {
    progress.end()
  }
  const syncSummary = await pushAgentBundleAfterCliMutation(agent, deps)
  return writeCapabilityOutcome(deps, {
    subtitle: `${agent}'s Teams sense is configured.`,
    summary: `Teams is ready for ${agent}.`,
    whatChanged: [
      "Capability: Teams sense",
      `Stored: ${stored.itemPath}`,
      "agent.json: senses.teams.enabled = true",
      "secret was not printed",
      ...(syncSummary ? [syncSummary] : []),
    ],
    nextMoves: [
      `Run ${startCommand(agent, deps)} so the daemon picks up the Teams sense change.`,
      `Reopen the connections screen with ouro connect --agent ${agent} whenever you want to review capabilities.`,
    ],
    fallbackLines: [
      `Teams connected for ${agent}`,
      "capability: Teams sense",
      `stored: ${stored.itemPath}`,
      "agent.json: senses.teams.enabled = true",
      "secret was not printed",
      "",
      `Next: run \`${startCommand(agent, deps)}\` so the daemon picks up the Teams sense change.`,
      ...(syncSummary ? [syncSummary] : []),
    ],
  })
}

/** Host accounts declared by every bundle agent that has BlueBubbles enabled. */
function declaredBlueBubblesHosts(bundlesRoot: string): Array<{ agent: string; hostUsername?: string }> {
  let entries: fs.Dirent[]
  try {
    entries = fs.readdirSync(bundlesRoot, { withFileTypes: true })
  } catch {
    return []
  }
  const declared: Array<{ agent: string; hostUsername?: string }> = []
  for (const entry of entries) {
    if (!entry.isDirectory() || !entry.name.endsWith(".ouro")) continue
    let parsed: { senses?: { bluebubbles?: { enabled?: unknown; hostUsername?: unknown } } }
    try {
      parsed = JSON.parse(fs.readFileSync(path.join(bundlesRoot, entry.name, "agent.json"), "utf-8"))
    } catch {
      continue
    }
    const bluebubbles = parsed.senses?.bluebubbles
    if (bluebubbles?.enabled !== true) continue
    const hostUsername = typeof bluebubbles.hostUsername === "string" && bluebubbles.hostUsername.trim()
      ? bluebubbles.hostUsername.trim()
      : undefined
    declared.push({ agent: entry.name.slice(0, -".ouro".length), ...(hostUsername ? { hostUsername } : {}) })
  }
  return declared
}

export async function setupBlueBubblesHostForConnect(
  bridgeUsername: string,
  serverUrl: string,
  requestTimeoutMs: number,
  deps: OuroCliDeps,
  hostAccountDeps: {
    userInfo: () => { username: string; uid: number; homedir: string }
    execFileSync: (file: string, args: string[], options: { encoding: "utf8" }) => string
  } = {
    userInfo: os.userInfo,
    execFileSync: execFileSync as (file: string, args: string[], options: { encoding: "utf8" }) => string,
  },
): Promise<{ summary: string; bridgeUsername: string; bridgeUid: number; bridgeHomeDir: string }> {
  if (deps.setupBlueBubblesHost) return deps.setupBlueBubblesHost({ bridgeUsername })
  installBlueBubblesHostSharedHelper({
    assetPath: path.resolve(__dirname, "../../../assets/bluebubbles-host"),
  })
  const currentUser = hostAccountDeps.userInfo()
  if (bridgeUsername === currentUser.username) {
    const host = await runBlueBubblesHostAction("install", createDefaultBlueBubblesHostDeps({ serverUrl, requestTimeoutMs, fetchImpl: deps.fetchImpl }))
    return {
      summary: `host: native LaunchAgent ${host.state.service}; process ${host.state.process}`,
      bridgeUsername,
      bridgeUid: currentUser.uid,
      bridgeHomeDir: currentUser.homedir,
    }
  }
  const uidText = hostAccountDeps.execFileSync("id", ["-u", bridgeUsername], { encoding: "utf8" }).trim()
  const bridgeUid = Number(uidText)
  const homeRecord = hostAccountDeps.execFileSync("dscl", [".", "-read", `/Users/${bridgeUsername}`, "NFSHomeDirectory"], { encoding: "utf8" }).trim()
  const bridgeHomeDir = homeRecord.replace(/^NFSHomeDirectory:\s*/, "").trim()
  if (!Number.isInteger(bridgeUid) || !bridgeHomeDir) throw new Error(`could not resolve BlueBubbles macOS account ${bridgeUsername}`)
  const handoff = requestCrossUserBlueBubblesHostAction({
    action: "install",
    username: bridgeUsername,
    uid: bridgeUid,
    targetHomeDir: bridgeHomeDir,
    originHomeDir: deps.homeDir ?? os.homedir(),
  })
  return {
    summary: `human-required: run in ${bridgeUsername}'s logged-in desktop Terminal: ${handoff.helperCommand}\ncollect: ${handoff.collectCommand}`,
    bridgeUsername,
    bridgeUid,
    bridgeHomeDir,
  }
}

async function executeConnectBlueBubbles(agent: string, deps: OuroCliDeps): Promise<string> {
  if (agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent runtime credentials. Attach BlueBubbles on the hatchling agent instead.")
  }
  const promptInput = requirePromptInput(deps, "BlueBubbles setup")
  const promptSecret = requirePromptSecret(deps, "BlueBubbles password entry")
  writeConnectorIntro(deps, {
    title: "Connect BlueBubbles",
    subtitle: `${agent} gets a local Messages bridge on this machine.`,
    summary: "Attach this Mac's BlueBubbles bridge without pretending it travels anywhere else.",
    sections: [
      {
        title: "Unlocks",
        lines: [
          "Local iMessage bridge access on this machine only.",
        ],
      },
      {
        title: "What you need",
        lines: [
          "A BlueBubbles server URL and app password.",
          "The app password stays hidden while you type.",
        ],
      },
      {
        title: "Where it lives",
        lines: [
          `${agent}'s machine runtime config for this machine.`,
          "It does not travel to other machines unless you attach them too.",
        ],
      },
    ],
    fallbackLines: [
      `Connect BlueBubbles for ${agent}`,
      "This is a local attachment for this machine.",
      "The app password stays hidden while you type.",
    ],
  })
  const serverUrl = (await promptInput("BlueBubbles server URL for this machine: ")).trim()
  if (!serverUrl) throw new Error("BlueBubbles server URL cannot be blank")
  const password = (await promptSecret("BlueBubbles app password: ")).trim()
  if (!password) throw new Error("BlueBubbles app password cannot be blank")
  const port = parseOptionalPort(await promptInput("Local webhook port [18790]: "), 18790, "BlueBubbles webhook port")
  const webhookPath = normalizeWebhookPath(await promptInput("Local webhook path [/bluebubbles-webhook]: "), "/bluebubbles-webhook")
  const requestTimeoutMs = parseOptionalPositiveInteger(await promptInput("Request timeout ms [30000]: "), 30000, "BlueBubbles request timeout")
  // Capture the operator's known iMessage handles so the BB ingest path can
  // filter group-chat echoes whose `isFromMe` flag was lost or never set.
  // Without this, the agent would ingest its own outbound message as inbound
  // and reply to itself (the "agent talking to itself" failure mode in groups).
  const ownHandlesRaw = (await promptInput("Your iMessage handle(s) — phone(s) and/or email(s) BlueBubbles attributes to your sent messages (comma-separated; needed for the group self-talk filter; blank to skip): ")).trim()
  const ownHandles = ownHandlesRaw
    ? ownHandlesRaw.split(",").map((h) => h.trim()).filter((h) => h.length > 0)
    : []
  // iMessage sends as whichever Apple ID the host account is signed in to, so the
  // host account is declared explicitly (never defaulted to whoever runs this).
  const declaredHost = readAgentConfigForAgent(agent, deps.bundlesRoot).config.senses?.bluebubbles.hostUsername
  const bridgeUsernameAnswer = (await promptInput(declaredHost
    ? `BlueBubbles macOS account username [${declaredHost}]: `
    : `macOS account signed in to ${agent}'s own Apple ID (BlueBubbles host): `)).trim()
  const bridgeUsername = bridgeUsernameAnswer || declaredHost
  if (!bridgeUsername) throw new Error(`BlueBubbles host account cannot be blank: name the macOS account signed in to ${agent}'s own Apple ID`)
  if (declaredHost) {
    const hostCheck = checkBlueBubblesHostTarget(bridgeUsername, [{ agent, hostUsername: declaredHost }])
    if (!hostCheck.ok) throw new Error(hostCheck.message)
  }
  const machineId = currentMachineId(deps)

  const progress = createHumanCommandProgress(deps, "connect bluebubbles")
  let stored: Awaited<ReturnType<typeof upsertMachineRuntimeCredentialConfig>>
  let daemonApply = "not applied"
  let hostSetup: Awaited<ReturnType<typeof setupBlueBubblesHostForConnect>>
  let webhookRegistration: Awaited<ReturnType<typeof reconcileBlueBubblesWebhookAfterConnect>>
  try {
    progress.startPhase("saving BlueBubbles attachment")
    progress.updateDetail("checking existing machine runtime config")
    const current = await refreshMachineRuntimeCredentialConfig(agent, machineId, { preserveCachedOnFailure: true })
    if (!current.ok && current.reason !== "missing") {
      progress.end()
      throw new Error(`cannot read existing machine runtime credentials from ${current.itemPath}: ${current.error}`)
    }
    // Declare the host account before installing anything under it.
    declareBlueBubblesHost(agent, bridgeUsername, deps)
    progress.updateDetail("configuring native BlueBubbles host continuity")
    hostSetup = await setupBlueBubblesHostForConnect(bridgeUsername, serverUrl, requestTimeoutMs, deps)
    const blueBubblesPatch: RuntimeCredentialConfig = {
      bluebubbles: {
        serverUrl,
        password,
        accountId: "default",
        ownHandles,
      },
      bluebubblesChannel: {
        port,
        webhookPath,
        requestTimeoutMs,
        bridgeUsername: hostSetup.bridgeUsername,
        bridgeUid: hostSetup.bridgeUid,
        bridgeHomeDir: hostSetup.bridgeHomeDir,
      },
    }
    progress.updateDetail("storing local machine config")
    stored = await mergeMachineRuntimeCredentialConfig(agent, machineId, blueBubblesPatch, providerCliNow(deps))
    progress.updateDetail("enabling BlueBubbles in agent.json")
    enableAgentSense(agent, "bluebubbles", deps)
    progress.completePhase("saving BlueBubbles attachment", "secret stored")
    daemonApply = await runCommandProgressPhase(
      progress,
      "applying BlueBubbles to running Ouro",
      () => applyLocalSenseChangeToRunningDaemon(agent, "BlueBubbles", deps, (message) => progress.updateDetail(message)),
      (result) => result,
    )
    progress.startPhase("verifying BlueBubbles webhook")
    const webhookInput = {
      serverUrl,
      password,
      callbackPort: port,
      callbackPath: webhookPath,
      agentName: agent,
      machineId,
      requestTimeoutMs,
      listenerReady: blueBubblesListenerReadyAfterApply(daemonApply),
      hostUsername: bridgeUsername,
    }
    webhookRegistration = await reconcileBlueBubblesWebhookAfterConnect(webhookInput, {
      ...(deps.reconcileBlueBubblesWebhook ? { reconcile: deps.reconcileBlueBubblesWebhook } : {}),
      ...(deps.fetchImpl ? { fetchImpl: deps.fetchImpl } : {}),
    })
    progress.completePhase("verifying BlueBubbles webhook", webhookRegistration.detail)
    progress.end()
  } catch (error) {
    progress.end()
    throw error
  }
  const syncSummary = await pushAgentBundleAfterCliMutation(agent, deps)
  return writeCapabilityOutcome(deps, {
    subtitle: `${agent}'s local bridge is attached.`,
    summary: `BlueBubbles is attached on this machine for ${agent}.`,
    whatChanged: [
      `Machine: ${machineId}`,
      `Stored: ${stored.itemPath}`,
      "agent.json: senses.bluebubbles.enabled = true",
      `Runtime: ${daemonApply}`,
      hostSetup.summary,
      formatBlueBubblesWebhookConnectLine(webhookRegistration),
      `ownHandles: ${ownHandles.length > 0 ? ownHandles.join(", ") : "(none — group self-talk filter inactive)"}`,
      "secret was not printed",
      ...(syncSummary ? [syncSummary] : []),
    ],
    nextMoves: [
      webhookRegistration.ok
        ? `Ouro owns and repairs the BlueBubbles [*] webhook for port ${port}${webhookPath}.`
        : "Run `ouro doctor --category Senses` after Ouro and BlueBubbles are running; the periodic reconciler will retry every 180 seconds.",
      "Run the collect command after any human-required cross-user helper handoff.",
      `Attach other machines separately if ${agent} should use BlueBubbles there too.`,
    ],
    fallbackLines: [
      `BlueBubbles attached for ${agent} on this machine`,
      `machine: ${machineId}`,
      `stored: ${stored.itemPath}`,
      "agent.json: senses.bluebubbles.enabled = true",
      `runtime: ${daemonApply}`,
      hostSetup.summary,
      formatBlueBubblesWebhookConnectLine(webhookRegistration),
      "secret was not printed",
      "",
      `webhook target: Ouro reconciles [*] automatically on port ${port}${webhookPath}`,
      ...(syncSummary ? [syncSummary] : []),
    ],
  })
}

interface MailroomSetupOutcome {
  mailboxAddress: string
  mode: "local" | "hosted"
  registryPath: string | null
  storePath: string | null
  hostedControlUrl?: string
  blobStoreLabel?: string
  stored: Awaited<ReturnType<typeof upsertRuntimeCredentialConfig>>
  syncSummary: string | null
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function readMailroomRegistryFromDisk(registryPath: string): MailroomRegistry | undefined {
  if (!fs.existsSync(registryPath)) return undefined
  const parsed = JSON.parse(fs.readFileSync(registryPath, "utf-8")) as unknown
  if (!isPlainRecord(parsed) || parsed.schemaVersion !== 1 || !Array.isArray(parsed.mailboxes)) {
    throw new Error(`mailroom registry at ${registryPath} is not a valid Mailroom registry`)
  }
  return parsed as unknown as MailroomRegistry
}

function mailroomPrivateKeys(mailroom: Record<string, unknown> | undefined): Record<string, string> {
  const keys = isPlainRecord(mailroom?.privateKeys) ? mailroom.privateKeys : {}
  return Object.fromEntries(Object.entries(keys).filter((entry): entry is [string, string] => typeof entry[1] === "string"))
}

interface HostedMailControlConfig {
  url: string
  token: string
}

interface HostedMailControlEnsureResponse {
  ok?: boolean
  error?: string
  mailboxAddress?: unknown
  generatedPrivateKeys?: unknown
  mailbox?: unknown
  publicRegistry?: unknown
  blobStore?: unknown
}

interface HostedMissingMailKeys {
  keyIds: string[]
  rotateMailbox: boolean
}

function hostedMailControlConfig(config: RuntimeCredentialConfig): HostedMailControlConfig | null {
  const workSubstrate = isPlainRecord(config.workSubstrate) ? config.workSubstrate : undefined
  if (!workSubstrate || stringField(workSubstrate, "mode") !== "hosted") return null
  const mailControl = isPlainRecord(workSubstrate.mailControl) ? workSubstrate.mailControl : undefined
  const url = mailControl ? stringField(mailControl, "url").replace(/\/+$/, "") : ""
  const token = mailControl ? (stringField(mailControl, "token") || stringField(mailControl, "adminToken")) : ""
  if (!url || !token) {
    throw new Error("hosted workSubstrate.mailControl requires url and token in the agent vault runtime/config item")
  }
  return { url, token }
}

function cleanHostedMailroomBase(existingMailroom: Record<string, unknown> | undefined): Record<string, unknown> {
  const base = { ...(existingMailroom ?? {}) }
  delete base.registryPath
  delete base.storePath
  delete base.sourceAlias
  return base
}

function requiredResponseRecord(value: unknown, label: string): Record<string, unknown> {
  if (!isPlainRecord(value)) throw new Error(`Mail Control response missing ${label}`)
  return value
}

function requiredResponseText(record: Record<string, unknown>, key: string, label: string): string {
  const value = stringField(record, key)
  if (!value) throw new Error(`Mail Control response missing ${label}`)
  return value
}

function responsePrivateKeys(value: unknown): Record<string, string> {
  if (!isPlainRecord(value)) return {}
  return Object.fromEntries(Object.entries(value).filter((entry): entry is [string, string] =>
    typeof entry[0] === "string" && typeof entry[1] === "string" && entry[1].trim().length > 0))
}

function requiredHostedKeyIds(body: HostedMailControlEnsureResponse): string[] {
  const keyId = isPlainRecord(body.mailbox) ? stringField(body.mailbox, "keyId") : ""
  return keyId ? [keyId] : []
}

function hostedMissingMailKeys(body: HostedMailControlEnsureResponse, keys: Record<string, string>): HostedMissingMailKeys {
  const missing = requiredHostedKeyIds(body).filter((keyId) => !keys[keyId])
  return { keyIds: missing, rotateMailbox: missing.length > 0 }
}

/**
 * Key ids the public registry declares for this agent, or `[]` when the
 * registry cannot be consulted.
 *
 * `requiredHostedKeyIds` derives the asserted set from the ensure response
 * alone, so anything the response omits is never asserted. The registry is
 * the authority on what mail is currently being encrypted to, so it is
 * consulted too. Only the agent's own mailboxes count: delegated source grants
 * are retired, and mail to them is no longer the agent's to read.
 *
 * Never throws. An unreachable registry degrades to the response-only
 * assertion, because refusing a setup that previously succeeded — on a machine
 * whose Azure credentials happen to be unavailable — would be a worse failure
 * than the one this guards against.
 *
 * The agent match is case-insensitive: the harness sends `agentId: agent`
 * verbatim in the ensure payload while registry records can carry the
 * lowercased form.
 */
async function hostedRegistryDeclaredKeyIds(input: {
  agent: string
  body: HostedMailControlEnsureResponse
  existingMailroom: Record<string, unknown> | undefined
  readRegistry: (config: MailroomRuntimeConfig) => Promise<MailroomRegistry>
}): Promise<string[]> {
  try {
    const publicRegistry = isPlainRecord(input.body.publicRegistry) ? input.body.publicRegistry : {}
    const managedIdentityClientId = stringField(input.existingMailroom ?? {}, "azureManagedIdentityClientId")
    const registry = await input.readRegistry({
      mailboxAddress: "",
      privateKeys: {},
      registryAzureAccountUrl: stringField(publicRegistry, "azureAccountUrl"),
      registryContainer: stringField(publicRegistry, "container"),
      registryBlob: stringField(publicRegistry, "blob"),
      ...(managedIdentityClientId ? { azureManagedIdentityClientId: managedIdentityClientId } : {}),
    })
    const wanted = input.agent.toLowerCase()
    const isThisAgent = (agentId: string): boolean => agentId.toLowerCase() === wanted
    return registry.mailboxes
      .filter((mailbox) => isThisAgent(mailbox.agentId))
      .map((mailbox) => mailbox.keyId)
      .filter((keyId) => keyId.trim().length > 0)
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "cli",
      event: "cli.hosted_mail_registry_assertion_skipped",
      message: "hosted mail key assertion could not consult the public registry",
      meta: { agent: input.agent, error: error instanceof Error ? error.message : String(error) },
    })
    return []
  }
}

function assertHostedPrivateKeys(input: {
  agent: string
  keys: Record<string, string>
  requiredKeyIds: string[]
}): void {
  for (const keyId of input.requiredKeyIds) {
    if (input.keys[keyId]) continue
    throw new Error(`hosted Mail Control references private mail key ${keyId}, but it was not returned and is not present in ${input.agent}'s vault runtime/config. Repair requires a fresh Mail Control one-time key response or rerunning setup with --rotate-missing-mail-keys.`)
  }
}

async function requestHostedMailControl(input: {
  fetchImpl: typeof fetch
  config: HostedMailControlConfig
  path: "/v1/mailboxes/ensure" | "/v1/mailboxes/rotate-keys"
  payload: Record<string, unknown>
  label: "ensure" | "key rotation"
}): Promise<HostedMailControlEnsureResponse> {
  const response = await input.fetchImpl(`${input.config.url}${input.path}`, {
    method: "POST",
    headers: {
      authorization: `Bearer ${input.config.token}`,
      "content-type": "application/json",
    },
    body: JSON.stringify(input.payload),
  })
  const body = await response.json() as HostedMailControlEnsureResponse
  if (!response.ok || body.ok === false) {
    throw new Error(`hosted Mail Control ${input.label} failed (${response.status}): ${body.error ?? response.statusText}`)
  }
  return body
}

interface MailSetupInput {
  rotateMissingMailKeys?: boolean
}

async function ensureAgentMailroom(
  agent: string,
  input: MailSetupInput,
  deps: OuroCliDeps,
  progressLabel: string,
): Promise<MailroomSetupOutcome> {
  if (agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent runtime credentials. Connect mail on the hatchling agent instead.")
  }
  const agentRoot = providerCliAgentRoot({ agent }, deps)
  const mailStateDir = path.join(agentRoot, "state", "mailroom")
  const progress = createHumanCommandProgress(deps, progressLabel)
  let stored: Awaited<ReturnType<typeof upsertRuntimeCredentialConfig>> | undefined
  let mailboxAddress = `${agent.toLowerCase()}@ouro.bot`
  let mode: MailroomSetupOutcome["mode"] = "local"
  let registryPath: string | null = path.join(mailStateDir, "registry.json")
  let storePath: string | null = mailStateDir
  let hostedControlUrl: string | undefined
  let blobStoreLabel: string | undefined
  try {
    progress.startPhase("checking Mailroom runtime config")
    const current = await refreshRuntimeCredentialConfig(agent, { preserveCachedOnFailure: true })
    if (!current.ok && current.reason !== "missing") {
      throw new Error(`cannot read existing runtime credentials from ${current.itemPath}: ${current.error}`)
    }
    const currentConfig = current.ok ? current.config : {}
    const existingMailroom = isPlainRecord(currentConfig.mailroom) ? currentConfig.mailroom : undefined
    const hostedConfig = hostedMailControlConfig(currentConfig)
    registryPath = stringField(existingMailroom ?? {}, "registryPath") || registryPath
    storePath = stringField(existingMailroom ?? {}, "storePath") || storePath
    let nextConfig: RuntimeCredentialConfig
    if (hostedConfig) {
      progress.updateDetail("calling hosted Mail Control")
      const fetchImpl = deps.fetchImpl ?? fetch
      const basePayload = { agentId: agent }
      let body = await requestHostedMailControl({
        fetchImpl,
        config: hostedConfig,
        path: "/v1/mailboxes/ensure",
        payload: basePayload,
        label: "ensure",
      })
      let generatedPrivateKeys = responsePrivateKeys(body.generatedPrivateKeys)
      const privateKeys = {
        ...mailroomPrivateKeys(existingMailroom),
        ...generatedPrivateKeys,
      }
      const missingKeys = hostedMissingMailKeys(body, privateKeys)
      if (missingKeys.keyIds.length > 0 && input.rotateMissingMailKeys) {
        progress.updateDetail("rotating missing hosted mail keys")
        body = await requestHostedMailControl({
          fetchImpl,
          config: hostedConfig,
          path: "/v1/mailboxes/rotate-keys",
          payload: {
            ...basePayload,
            rotateMailbox: missingKeys.rotateMailbox,
            reason: "missing private mail keys in agent vault",
          },
          label: "key rotation",
        })
        generatedPrivateKeys = responsePrivateKeys(body.generatedPrivateKeys)
        Object.assign(privateKeys, generatedPrivateKeys)
      }
      const registryKeyIds = await hostedRegistryDeclaredKeyIds({
        agent,
        body,
        existingMailroom,
        readRegistry: deps.readMailroomRegistry ?? readMailroomRegistry,
      })
      assertHostedPrivateKeys({
        agent,
        keys: privateKeys,
        // Union, not replacement: the response still names keys it just minted,
        // which a registry read taken before the write would not yet show.
        requiredKeyIds: [...new Set([...requiredHostedKeyIds(body), ...registryKeyIds])],
      })
      const publicRegistry = requiredResponseRecord(body.publicRegistry, "publicRegistry")
      const blobStore = requiredResponseRecord(body.blobStore, "blobStore")
      mailboxAddress = typeof body.mailboxAddress === "string" && body.mailboxAddress.trim()
        ? body.mailboxAddress.trim()
        : requiredResponseText(requiredResponseRecord(body.mailbox, "mailbox"), "canonicalAddress", "mailboxAddress")
      mode = "hosted"
      registryPath = null
      storePath = null
      hostedControlUrl = hostedConfig.url
      blobStoreLabel = `${requiredResponseText(blobStore, "azureAccountUrl", "blobStore.azureAccountUrl")}/${requiredResponseText(blobStore, "container", "blobStore.container")}`
      nextConfig = {
        ...currentConfig,
        mailroom: {
          ...cleanHostedMailroomBase(existingMailroom),
          mode,
          mailboxAddress,
          azureAccountUrl: requiredResponseText(blobStore, "azureAccountUrl", "blobStore.azureAccountUrl"),
          azureContainer: requiredResponseText(blobStore, "container", "blobStore.container"),
          registryAzureAccountUrl: requiredResponseText(publicRegistry, "azureAccountUrl", "publicRegistry.azureAccountUrl"),
          registryContainer: requiredResponseText(publicRegistry, "container", "publicRegistry.container"),
          registryBlob: requiredResponseText(publicRegistry, "blob", "publicRegistry.blob"),
          registryDomain: requiredResponseText(publicRegistry, "domain", "publicRegistry.domain"),
          registryRevision: requiredResponseText(publicRegistry, "revision", "publicRegistry.revision"),
          privateKeys,
        },
      }
    } else {
      progress.updateDetail("ensuring local Mailroom identity")
      const ensured = ensureMailboxRegistry({
        agentId: agent,
        registry: readMailroomRegistryFromDisk(registryPath!),
        keys: mailroomPrivateKeys(existingMailroom),
      })
      mailboxAddress = ensured.mailboxAddress
      fs.mkdirSync(path.dirname(registryPath!), { recursive: true })
      fs.mkdirSync(storePath!, { recursive: true })
      fs.writeFileSync(registryPath!, `${JSON.stringify(ensured.registry, null, 2)}\n`, "utf-8")
      nextConfig = {
        ...currentConfig,
        mailroom: {
          ...(existingMailroom ?? {}),
          mode,
          mailboxAddress,
          registryPath,
          storePath,
          privateKeys: ensured.keys,
        },
      }
    }
    progress.updateDetail("storing private mail keys in vault")
    stored = await upsertRuntimeCredentialConfig(agent, nextConfig, providerCliNow(deps))
    progress.updateDetail("enabling Mail sense in agent.json")
    enableAgentSense(agent, "mail", deps)
    progress.completePhase("checking Mailroom runtime config", "mail ready")
    progress.end()
  } catch (error) {
    progress.end()
    throw error
  }
  /* v8 ignore next -- defensive: successful setup always stores before leaving the guarded block. @preserve */
  if (!stored) throw new Error("Mailroom setup did not store runtime credentials")
  const syncSummary = await pushAgentBundleAfterCliMutation(agent, deps)
  return { mailboxAddress, mode, registryPath, storePath, hostedControlUrl, blobStoreLabel, stored, syncSummary }
}

async function executeConnectMail(agent: string, deps: OuroCliDeps, input: MailSetupInput = {}): Promise<string> {
  writeConnectorIntro(deps, {
    title: "Connect Agent Mail",
    subtitle: `${agent} gets a private Mailroom identity.`,
    summary: "Provision a vault-coupled mailbox, encrypted local store, and Mail sense.",
    sections: [
      {
        title: "Unlocks",
        lines: [
          "Private agent mail at the agent's canonical @ouro.bot address.",
          "Bounded read tools with access logging.",
        ],
      },
      {
        title: "What you need",
        lines: [
          "No mail password is printed or pasted; Ouro generates mail keys and stores private keys in the agent vault.",
        ],
      },
      {
        title: "Where it lives",
        lines: [
          `${agent}'s vault runtime/config item for private keys and Mailroom coordinates.`,
          `${agent}'s bundle state for non-secret registry and local encrypted mail cache.`,
        ],
      },
    ],
    fallbackLines: [
      `Connect Agent Mail for ${agent}`,
      "Ouro generates mail keys and stores private keys in the agent vault.",
      "The registry and encrypted local store live under the agent bundle state.",
    ],
  })
  const outcome = await ensureAgentMailroom(agent, {
    ...(input.rotateMissingMailKeys ? { rotateMissingMailKeys: true } : {}),
  }, deps, "connect mail")
  return writeCapabilityOutcome(deps, {
    subtitle: `${agent}'s Mail sense is configured.`,
    summary: `Agent Mail is ready for ${agent}.`,
    whatChanged: [
      `Mailbox: ${outcome.mailboxAddress}`,
      ...(outcome.hostedControlUrl ? [`Hosted Mail Control: ${outcome.hostedControlUrl}`] : []),
      ...(outcome.blobStoreLabel ? [`Blob store: ${outcome.blobStoreLabel}`] : []),
      ...(outcome.registryPath ? [`Registry: ${outcome.registryPath}`] : []),
      ...(outcome.storePath ? [`Encrypted store: ${outcome.storePath}`] : []),
      `Stored: ${outcome.stored.itemPath}`,
      "agent.json: senses.mail.enabled = true",
      "private mail keys were not printed",
      ...(outcome.syncSummary ? [outcome.syncSummary] : []),
    ],
    nextMoves: [
      `Run ${startCommand(agent, deps)} so the daemon picks up the Mail sense.`,
    ],
    fallbackLines: [
      `Agent Mail connected for ${agent}`,
      `mailbox: ${outcome.mailboxAddress}`,
      ...(outcome.hostedControlUrl ? [`Hosted Mail Control: ${outcome.hostedControlUrl}`] : []),
      ...(outcome.blobStoreLabel ? [`Blob store: ${outcome.blobStoreLabel}`] : []),
      ...(outcome.registryPath ? [`registry: ${outcome.registryPath}`] : []),
      ...(outcome.storePath ? [`encrypted store: ${outcome.storePath}`] : []),
      `stored: ${outcome.stored.itemPath}`,
      "agent.json: senses.mail.enabled = true",
      "private mail keys were not printed",
      "",
      `Next: run \`${startCommand(agent, deps)}\` so the daemon picks up the Mail sense.`,
      ...(outcome.syncSummary ? [outcome.syncSummary] : []),
    ],
  })
}

async function executeAccountEnsure(
  command: Extract<ResolvedOuroCliCommand, { kind: "account.ensure" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (runsOnV2(command.agent, deps)) {
    const { connectOnV2 } = await import("./connect-v2")
    return connectOnV2({ ...command, kind: "connect", target: "mail" }, deps)
  }
  writeConnectorIntro(deps, {
    title: "Ensure Agent Account",
    subtitle: `${command.agent}'s Ouro work substrate gets its vault-backed coordinates.`,
    summary: "Prepare the portable runtime account shape that couples vault, Mailroom, and enabled senses.",
    sections: [
      {
        title: "Account substrate",
        lines: [
          "runtime/config remains the private vault item for portable integration secrets.",
          "Mailroom gets a private native mailbox.",
          "agent.json records that the Mail sense is enabled.",
        ],
      },
      {
        title: "Human-only edges",
        lines: [
          "This command does not perform browser auth, DNS edits, MX cutover, or autonomous sending enablement.",
        ],
      },
    ],
    fallbackLines: [
      `Ensure Ouro work substrate for ${command.agent}`,
      "This creates or preserves runtime/config Mailroom coordinates and enables the Mail sense.",
    ],
  })
  const outcome = await ensureAgentMailroom(command.agent, {
    ...(command.rotateMissingMailKeys ? { rotateMissingMailKeys: true } : {}),
  }, deps, "account ensure")
  return writeCapabilityOutcome(deps, {
    subtitle: `${command.agent}'s work substrate account is configured.`,
    summary: `Ouro work substrate is ready for ${command.agent}.`,
    whatChanged: [
      "Vault item: runtime/config",
      `Mailbox: ${outcome.mailboxAddress}`,
      ...(outcome.hostedControlUrl ? [`Hosted Mail Control: ${outcome.hostedControlUrl}`] : []),
      ...(outcome.blobStoreLabel ? [`Blob store: ${outcome.blobStoreLabel}`] : []),
      ...(outcome.registryPath ? [`Registry: ${outcome.registryPath}`] : []),
      ...(outcome.storePath ? [`Encrypted store: ${outcome.storePath}`] : []),
      "agent.json: senses.mail.enabled = true",
      "private mail keys were not printed",
      ...(outcome.syncSummary ? [outcome.syncSummary] : []),
    ],
    nextMoves: [
      `Run ${startCommand(command.agent, deps)} so the daemon picks up the Mail sense.`,
      "Keep production MX and autonomous send disabled until the final explicit confirmation.",
    ],
    fallbackLines: [
      `Ouro work substrate ready for ${command.agent}`,
      "vault: runtime/config",
      `mailbox: ${outcome.mailboxAddress}`,
      ...(outcome.hostedControlUrl ? [`Hosted Mail Control: ${outcome.hostedControlUrl}`] : []),
      ...(outcome.blobStoreLabel ? [`Blob store: ${outcome.blobStoreLabel}`] : []),
      ...(outcome.registryPath ? [`registry: ${outcome.registryPath}`] : []),
      ...(outcome.storePath ? [`encrypted store: ${outcome.storePath}`] : []),
      "agent.json: senses.mail.enabled = true",
      "private mail keys were not printed",
      ...(outcome.syncSummary ? [outcome.syncSummary] : []),
    ],
  })
}

function stringField(record: Record<string, unknown>, key: string): string {
  const value = record[key]
  return typeof value === "string" ? value.trim() : ""
}

interface TrackedMailOperation {
  record: BackgroundOperationRecord
  running: (summary: string) => void
  update: (
    summary: string,
    detail?: string,
    progress?: { current?: number; total?: number; unit?: string },
  ) => void
  succeed: (summary: string, detail: string, result: Record<string, unknown>) => Promise<void>
  fail: (
    error: unknown,
    summary: string,
    detail: string,
    remediation: string[],
  ) => Promise<void>
}

function cliNowIso(deps: OuroCliDeps): string {
  return new Date(deps.now?.() ?? Date.now()).toISOString()
}

function makeBackgroundOperationId(): string {
  return `op_mail_backfill_${randomUUID().slice(0, 8)}`
}

function buildMailOperationPrivateWakeCommand(
  agentName: string,
  record: BackgroundOperationRecord,
): Extract<DaemonCommand, { kind: "private.wake" }> {
  const status = record.status === "failed" ? "failed" : "succeeded"
  return {
    kind: "private.wake",
    agent: agentName,
    reason: "mail background operation private attention",
    triggerSource: "mail-background-operation",
    budgetClass: "interactive",
    idempotencyKey: `mail-operation:${agentName}:${record.id}:${status}`,
    originRefs: [
      { kind: "background-operation", id: record.id },
      { kind: "mail-operation", id: record.kind },
      { kind: "mail-operation-status", id: status },
    ],
  }
}

async function notifyMailOperation(
  agentName: string,
  record: BackgroundOperationRecord & { detail: string },
  deps: OuroCliDeps,
): Promise<void> {
  const lines = [
    "[Background Operation]",
    `${record.title} ${record.status === "failed" ? "failed" : "finished"}.`,
    `operation: ${record.id}`,
    `status: ${record.status}`,
    `summary: ${record.summary}`,
    `detail: ${record.detail}`,
    ...(record.error?.message ? [`error: ${record.error.message}`] : []),
    ...(record.remediation && record.remediation.length > 0 ? ["", "next steps:", ...record.remediation.map((step) => `- ${step}`)] : []),
    "",
    "Use query_active_work for the live background-work view before drilling into mail details.",
  ]
  const agentRoot = providerCliAgentRoot({ agent: agentName }, deps)
  const content = lines.join("\n")
  queuePendingMessage(path.join(agentRoot, "state", "pending", "self", "inner", "dialog"), {
    from: "mailroom",
    friendId: "self",
    channel: "inner",
    key: "dialog",
    content,
    timestamp: deps.now?.() ?? Date.now(),
    mode: "reflect",
  })
  await queueMailOperationTargetNotification(agentName, content, deps).catch(() => undefined)
  await deps.sendCommand(deps.socketPath, buildMailOperationPrivateWakeCommand(agentName, record))
    .then(() => undefined)
    .catch(() => undefined)
}

async function queueMailOperationTargetNotification(
  agentName: string,
  content: string,
  deps: OuroCliDeps,
): Promise<void> {
  const agentRoot = providerCliAgentRoot({ agent: agentName }, deps)
  const friendsDir = path.join(agentRoot, "friends")
  const sessionsDir = path.join(agentRoot, "state", "sessions")
  const mcpTarget = listSessionActivity({
    sessionsDir,
    friendsDir,
    agentName,
  }).find((candidate) => candidate.channel === "mcp")
  if (mcpTarget) {
    queuePendingMessage(path.join(agentRoot, "state", "pending", mcpTarget.friendId, mcpTarget.channel, mcpTarget.key), {
      from: "mailroom",
      friendId: mcpTarget.friendId,
      channel: mcpTarget.channel,
      key: mcpTarget.key,
      content,
      timestamp: deps.now?.() ?? Date.now(),
      mode: "relay",
    })
    return
  }
  const { FileFriendStore } = await import("@ouro.bot/friends")
  const candidates = await listTargetSessionCandidates({
    sessionsDir,
    friendsDir,
    agentName,
    friendStore: new FileFriendStore(friendsDir),
  })
  const target = candidates.find((candidate) => candidate.delivery.mode !== "blocked")
  if (!target) return
  queuePendingMessage(path.join(agentRoot, "state", "pending", target.friendId, target.channel, target.key), {
    from: "mailroom",
    friendId: target.friendId,
    channel: target.channel,
    key: target.key,
    content,
    timestamp: deps.now?.() ?? Date.now(),
    mode: "relay",
  })
}

function ensureTrackedMailOperation(input: {
  agentName: string
  deps: OuroCliDeps
  operationId?: string
  kind: "mail.backfill-indexes"
  title: string
  queuedSummary: string
}): TrackedMailOperation | null {
  if (!input.operationId) return null
  const operationId = input.operationId
  const agentRoot = providerCliAgentRoot({ agent: input.agentName }, input.deps)
  const existing = readBackgroundOperation({
    agentName: input.agentName,
    agentRoot,
    id: operationId,
  })
  const record = existing ?? startBackgroundOperation({
    agentName: input.agentName,
    agentRoot,
    id: operationId,
    kind: input.kind,
    title: input.title,
    summary: input.queuedSummary,
    createdAt: cliNowIso(input.deps),
  })
  return {
    record,
    running: (summary) => {
      markBackgroundOperationRunning({
        agentName: input.agentName,
        agentRoot,
        id: operationId,
        startedAt: cliNowIso(input.deps),
        summary,
      })
    },
    update: (summary, detail, progress) => {
      updateBackgroundOperation({
        agentName: input.agentName,
        agentRoot,
        id: operationId,
        summary,
        updatedAt: cliNowIso(input.deps),
        ...(detail ? { detail } : {}),
        ...(progress ? { progress } : {}),
      })
    },
    succeed: async (summary, detail, result) => {
      const completed = completeBackgroundOperation({
        agentName: input.agentName,
        agentRoot,
        id: operationId,
        finishedAt: cliNowIso(input.deps),
        summary,
        detail,
        result,
      })
      await notifyMailOperation(input.agentName, { ...completed, detail }, input.deps)
    },
    fail: async (error, summary, detail, remediation) => {
      const failed = failBackgroundOperation({
        agentName: input.agentName,
        agentRoot,
        id: operationId,
        finishedAt: cliNowIso(input.deps),
        summary,
        detail,
        error: error instanceof Error ? error.message : String(error),
        remediation,
      })
      await notifyMailOperation(input.agentName, { ...failed, detail }, input.deps)
    },
  }
}

async function launchBackgroundMailCommand(
  command: Extract<ResolvedOuroCliCommand, { kind: "mail.backfill-indexes" }>,
  deps: OuroCliDeps,
  args: string[],
  title: string,
  queuedSummary: string,
): Promise<string> {
  const spawnBackgroundCli = deps.spawnBackgroundCli
  if (!spawnBackgroundCli) {
    throw new Error("background CLI launch is not available in this runtime")
  }
  const operationId = makeBackgroundOperationId()
  const agentRoot = providerCliAgentRoot({ agent: command.agent }, deps)
  startBackgroundOperation({
    agentName: command.agent,
    agentRoot,
    id: operationId,
    kind: command.kind,
    title,
    summary: queuedSummary,
    createdAt: cliNowIso(deps),
  })
  try {
    await spawnBackgroundCli([process.argv[1]!, ...args, "--foreground", "--operation-id", operationId])
  } catch (error) {
    failBackgroundOperation({
      agentName: command.agent,
      agentRoot,
      id: operationId,
      finishedAt: cliNowIso(deps),
      summary: `${title} could not be started`,
      error: error instanceof Error ? error.message : String(error),
      remediation: ["retry the command once the local runtime is healthy"],
    })
    throw error
  }
  const message = [
    `Started background ${title} for ${command.agent}`,
    `operation: ${operationId}`,
    `${command.agent} will be woken on failure or completion.`,
    "Use query_active_work only when a live status check is actually needed.",
  ].join("\n")
  deps.writeStdout(message)
  return message
}

async function executeMailBackfillIndexes(
  command: Extract<ResolvedOuroCliCommand, { kind: "mail.backfill-indexes" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (!command.foreground) {
    return launchBackgroundMailCommand(
      command,
      deps,
      [
        "mail",
        "backfill-indexes",
        "--agent",
        command.agent,
      ],
      "mail index repair",
      "queued hosted mail index repair",
    )
  }
  const progress = createHumanCommandProgress(deps, "mail index repair")
  const trackedOperation = ensureTrackedMailOperation({
    agentName: command.agent,
    deps,
    operationId: command.operationId,
    kind: "mail.backfill-indexes",
    title: "mail index repair",
    queuedSummary: "queued hosted mail index repair",
  })
  try {
    trackedOperation?.running("resolving Mailroom store")
    progress.startPhase("resolving Mailroom store")
    const runtime = await refreshRuntimeCredentialConfig(command.agent, { preserveCachedOnFailure: true })
    if (!runtime.ok) {
      progress.end()
      throw new Error(`cannot read Mailroom config from ${runtime.itemPath}: ${runtime.error}`)
    }
    const resolved = resolveMailroomReader(command.agent)
    if (!resolved.ok) {
      progress.end()
      throw new Error(resolved.error)
    }
    if (resolved.storeKind !== "azure-blob") {
      progress.completePhase("resolving Mailroom store", "not needed")
      progress.end()
      const message = [
        `Hosted mail index backfill not needed for ${command.agent}`,
        `store: ${resolved.storeLabel}`,
        "This agent is using the local file Mailroom store, so recent mail reads do not depend on hosted blob indexes.",
      ].join("\n")
      await trackedOperation?.succeed(
        "hosted mail index repair not needed",
        `store: ${resolved.storeLabel}`,
        { indexed: 0, store: resolved.storeLabel, reason: "local-file-store" },
      )
      deps.writeStdout(message)
      return message
    }
    const store = resolved.store as {
      backfillMessageIndexes?: (
        agentId?: string,
        onProgress?: (progress: { scanned: number; indexed: number; failures: number; total: number }) => void,
      ) => Promise<number>
    }
    if (typeof store.backfillMessageIndexes !== "function") {
      progress.end()
      throw new Error(`hosted Mailroom store for ${command.agent} does not expose index backfill`)
    }
    progress.updateDetail("backfilling hosted message indexes")
    trackedOperation?.update("backfilling hosted message indexes")
    const indexed = await store.backfillMessageIndexes(command.agent, (backfillProgress) => {
      trackedOperation?.update(
        "backfilling hosted message indexes",
        `indexed ${backfillProgress.indexed} of ${backfillProgress.total}`,
        {
          current: backfillProgress.scanned,
          total: backfillProgress.total,
          unit: "blobs",
        },
      )
    })
    progress.completePhase("resolving Mailroom store", "backfilled")
    progress.end()
    const message = [
      `Backfilled hosted mail indexes for ${command.agent}`,
      `store: ${resolved.storeLabel}`,
      `indexed: ${indexed}`,
      "Safe to rerun. Existing index entries are rewritten in place.",
    ].join("\n")
    await trackedOperation?.succeed(
      "hosted mail index repair finished",
      `indexed ${indexed} message indexes`,
      { indexed, store: resolved.storeLabel },
    )
    deps.writeStdout(message)
    return message
  } catch (error) {
    progress.end()
    await trackedOperation?.fail(
      error,
      "hosted mail index repair failed",
      "store resolution or blob backfill failed",
      [
        "rerun the hosted index repair to retry remaining blobs",
        "if the same residue repeats, inspect the failed blob ids and timeouts",
      ],
    )
    throw error
  }
}

export async function executeConnectProviders(agent: string, deps: OuroCliDeps): Promise<string> {
  const choices = runsOnV2(agent, deps) ? V2_PROVIDERS : CONNECT_PROVIDER_CHOICES
  const promptInput = canAskPerson(deps) ? deps.promptInput : undefined
  if (!promptInput) {
    const message = [
      `Provider auth for ${agent}`,
      "Run one of:",
      ...choices.map((provider) => `  ouro auth --agent ${agent} --provider ${provider}`),
    ].join("\n")
    deps.writeStdout(message)
    return message
  }
  const choice = (await promptInput([
    `Which provider should ${agent} use credentials for?`,
    ...choices.map((provider) => `  - ${provider}`),
    "",
    "Provider: ",
  ].join("\n"))).trim().toLowerCase()
  if (!isAgentProvider(choice)) {
    throw new Error(`Unknown provider '${choice}'. Use ${choices.join("|")}.`)
  }
  return executeAuthRun({ kind: "auth.run", agent, provider: choice }, deps)
}

function machineRuntimeReadStatus(
  runtime: Extract<RuntimeCredentialConfigReadResult, { ok: false }>,
): "not attached" | "locked" | "needs attention" {
  if (runtime.reason === "missing") return "not attached"
  if (/locked/i.test(runtime.error)) return "locked"
  return "needs attention"
}

function connectMenuTarget(answer: string): "providers" | "perplexity" | "embeddings" | "teams" | "bluebubbles" | "mail" | "voice" | "a2a" | "workbench" | "cancel" {
  const normalized = answer.trim().toLowerCase()
  if (normalized === "1" || normalized === "providers" || normalized === "provider" || normalized === "auth") return "providers"
  if (normalized === "2" || normalized === "perplexity" || normalized === "perplexity-search" || normalized === "search") return "perplexity"
  if (normalized === "3" || normalized === "embeddings" || normalized === "embedding" || normalized === "memory" || normalized === "note-search" || normalized === "notes") return "embeddings"
  if (normalized === "4" || normalized === "teams" || normalized === "msteams" || normalized === "microsoft-teams") return "teams"
  if (normalized === "5" || normalized === "bluebubbles" || normalized === "imessage" || normalized === "messages") return "bluebubbles"
  if (normalized === "6" || normalized === "mail" || normalized === "email" || normalized === "mailroom") return "mail"
  if (normalized === "7" || normalized === "voice" || normalized === "audio" || normalized === "speech") return "voice"
  /* v8 ignore next -- direct `ouro connect a2a` covers behavior; interactive menu requires broader provider/vault readiness work @preserve */
  if (normalized === "8" || normalized === "a2a" || normalized === "agent2agent" || normalized === "agent-to-agent") return "a2a"
  if (normalized === "9" || normalized === "workbench" || normalized === "ouro-workbench" || normalized === "terminal-workbench") return "workbench"
  return "cancel"
}

async function executeConnectVoice(agent: string, deps: OuroCliDeps): Promise<string> {
  const agentPathSegment = agent.trim().toLowerCase().replace(/[^a-z0-9._-]+/g, "-").replace(/^-+|-+$/g, "") || "agent"
  const message = [
    `Voice foundation for ${agent}`,
    "Voice is one sense with multiple transports. Preferred phone setup is OpenAI Realtime over SIP:",
    `  ouro vault config set --agent ${agent} --key voice.openaiRealtimeApiKey`,
    `  ouro vault config set --agent ${agent} --key voice.openaiSipProjectId`,
    `  ouro vault config set --agent ${agent} --key voice.openaiSipWebhookSecret`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.openaiSipWebhookPath --value /voice/agents/${agentPathSegment}/sip/openai`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioConversationEngine --value openai-sip`,
    "Legacy cascade fallback uses portable ElevenLabs settings:",
    `  ouro vault config set --agent ${agent} --key integrations.elevenLabsApiKey`,
    `  ouro vault config set --agent ${agent} --key integrations.elevenLabsVoiceId`,
    "Legacy cascade fallback also uses this machine's Whisper.cpp attachment:",
    `  ouro vault config set --agent ${agent} --scope machine --key voice.whisperCliPath`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.whisperModelPath`,
    "Optional managed Twilio phone transport setup:",
    `  ouro vault config set --agent ${agent} --key voice.twilioAccountSid`,
    `  ouro vault config set --agent ${agent} --key voice.twilioAuthToken`,
    `  ouro vault config set --agent ${agent} --key voice.twilioFromNumber --value <your Twilio phone number>`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioPublicUrl`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioBasePath --value /voice/agents/${agentPathSegment}/twilio`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioPort --value 18910`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioTransportMode --value media-stream`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioPlaybackMode --value stream`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioGreetingPrebufferMs --value 12000`,
    `  ouro vault config set --agent ${agent} --scope machine --key voice.twilioDefaultFriendId --value <friend-id>`,
    `Then enable agent.json: senses.voice.enabled = true and restart with \`${startCommand(agent, deps)}\`.`,
    `The managed Voice entrypoint will listen at POST <public-url>/voice/agents/${agentPathSegment}/twilio/incoming.`,
    `The OpenAI SIP webhook should be registered as POST <public-url>/voice/agents/${agentPathSegment}/sip/openai for realtime.call.incoming events.`,
    `Standalone local smoke remains available with: node dist/senses/voice-twilio-entry.js --agent ${agent} --port 18910 --public-url https://<cloudflare-tunnel>.`,
    "Meeting links use URL intake plus BlackHole/Multi-Output readiness checks. Phone testing should use SIP when the carrier can route it; media-stream remains the fallback for raw audio injection and cascade compatibility.",
  ].join("\n")
  deps.writeStdout(message)
  return message
}

async function executeConnectA2A(agent: string, deps: OuroCliDeps, bind: { host?: string; port?: number; publicUrl?: string } = {}): Promise<string> {
  const { defaultA2APort } = await import("../../a2a/config")
  enableAgentSense(agent, "a2a", deps)
  const syncSummary = await pushAgentBundleAfterCliMutation(agent, deps)
  // Bind address, port and advertised URL are per machine (D-038): a tailnet IP on one
  // host means nothing on another, so they live in this machine's runtime config.
  const a2a = {
    ...(bind.host !== undefined ? { host: bind.host } : {}),
    ...(bind.port !== undefined ? { port: bind.port } : {}),
    ...(bind.publicUrl !== undefined ? { publicUrl: bind.publicUrl } : {}),
  }
  if (Object.keys(a2a).length > 0) await mergeMachineRuntimeCredentialConfig(agent, currentMachineId(deps), { a2a }, providerCliNow(deps))
  const port = bind.port ?? defaultA2APort(agent)
  const message = [
    `A2A connected for ${agent}`,
    ...(Object.keys(a2a).length > 0 ? [`This machine's A2A listener: ${bind.host ?? "127.0.0.1"}:${port}${bind.publicUrl ? `, advertised as ${bind.publicUrl}` : ""} (applies on the next \`${startCommand(agent, deps)}\`).`] : []),
    `The daemon-managed A2A sense will listen locally on port ${port} after \`${startCommand(agent, deps)}\`.`,
    `Local agent card: http://127.0.0.1:${port}/.well-known/agent-card.json`,
    `Local JSON-RPC endpoint: http://127.0.0.1:${port}/a2a`,
    "For a public endpoint, expose that local port through your chosen tunnel and publish the resulting base URL:",
    `  ouro a2a card --agent ${agent} --base-url https://<public-host>`,
    "Onboard a peer into the existing friend model:",
    `  ouro a2a onboard --agent ${agent} --card-url https://<peer>/.well-known/agent-card.json --trust friend`,
    ...(syncSummary ? [syncSummary] : []),
  ].join("\n")
  deps.writeStdout(message)
  return message
}

function parseCanonicalTelegramId(value: string, label: string): string {
  const trimmed = value.trim()
  if (!/^[1-9][0-9]*$/u.test(trimmed)) {
    throw new Error(`${label} must be a canonical positive decimal string`)
  }
  return trimmed
}

async function executeConnectTelegram(agent: string, deps: OuroCliDeps): Promise<string> {
  if (agent === "SerpentGuide") {
    throw new Error("SerpentGuide has no persistent runtime credentials. Connect Telegram on the hatchling agent instead.")
  }
  const promptInput = requirePromptInput(deps, "Telegram setup")
  const promptSecret = requirePromptSecret(deps, "Telegram bot token entry")
  const botToken = (await promptSecret("Telegram bot token: ")).trim()
  if (!/^[0-9]+:[A-Za-z0-9_-]+$/u.test(botToken)) throw new Error("Telegram bot token has an invalid format")
  const authorizedUserId = parseCanonicalTelegramId(
    await promptInput("Authorized Telegram user ID: "),
    "Telegram authorized user ID",
  )
  const authorizedChatId = parseCanonicalTelegramId(
    await promptInput("Authorized private Telegram chat ID: "),
    "Telegram authorized chat ID",
  )

  const progress = createHumanCommandProgress(deps, "connect telegram")
  let stored: { revision: string; itemPath: string }
  try {
    stored = await runCommandProgressPhase(
      progress,
      "saving Telegram setup",
      async () => {
        progress.updateDetail("checking existing runtime config")
        const current = await refreshRuntimeCredentialConfig(agent, { preserveCachedOnFailure: true })
        if (!current.ok && current.reason !== "missing") {
          throw new Error(`cannot read existing runtime credentials from ${current.itemPath}: ${current.error}`)
        }
        progress.updateDetail("storing private Telegram coordinates in the agent vault")
        return upsertRuntimeCredentialConfig(agent, {
          ...(current.ok ? current.config : {}),
          telegramBotToken: botToken,
          telegramAuthorizedUserId: authorizedUserId,
          telegramAuthorizedChatId: authorizedChatId,
        }, providerCliNow(deps))
      },
      () => "private Telegram coordinates stored",
    )
    progress.updateDetail("enabling Telegram in agent.json")
    enableAgentSense(agent, "telegram", deps)
  } finally {
    progress.end()
  }
  const syncSummary = await pushAgentBundleAfterCliMutation(agent, deps)
  return writeCapabilityOutcome(deps, {
    subtitle: `${agent}'s private Telegram sense is configured.`,
    summary: `Telegram is ready for ${agent}.`,
    whatChanged: [
      "Capability: private Telegram sense",
      `Stored: ${stored.itemPath}`,
      "agent.json: senses.telegram.enabled = true",
      "token and numeric IDs were not printed",
      ...(syncSummary ? [syncSummary] : []),
    ],
    nextMoves: [`Run ${startCommand(agent, deps)} so the daemon starts the Telegram long poll.`],
    fallbackLines: [
      `Telegram connected for ${agent}`,
      "capability: private Telegram sense",
      `stored: ${stored.itemPath}`,
      "agent.json: senses.telegram.enabled = true",
      "token and numeric IDs were not printed",
      "",
      `Next: run \`${startCommand(agent, deps)}\` so the daemon starts the Telegram long poll.`,
      ...(syncSummary ? [syncSummary] : []),
    ],
  })
}

async function executeConnectWorkbench(agent: string, deps: OuroCliDeps): Promise<string> {
  const { workbenchMcpCommand } = readConnectBaySenseFlags(agent, deps)
  const changed = removeWorkbenchMcpRegistration(agent, deps)
  const syncSummary = changed ? await pushAgentBundleAfterCliMutation(agent, deps) : ""
  const executablePath = findInstalledWorkbenchMcp(deps, workbenchMcpCommand)
  if (!executablePath) {
    throw new Error([
      `Ouro Workbench is not installed for ${agent} on this machine.`,
      changed
        ? "agent.json: removed stale senses.workbench / mcpServers.ouro_workbench entries"
        : "agent.json: no Workbench entries needed or written",
      ...(syncSummary ? [syncSummary] : []),
      "Expected the MCP executable at one of:",
      ...defaultWorkbenchMcpCandidates(deps).map((candidate) => `  ${candidate}`),
      "Install or copy Ouro Workbench.app there, then run:",
      `  ouro connect workbench --agent ${agent}`,
    ].join("\n"))
  }

  const message = [
    `Workbench runtime injection ready for ${agent}`,
    `OuroWorkbenchMCP found: ${executablePath}`,
    changed
      ? "agent.json: removed stale senses.workbench / mcpServers.ouro_workbench entries"
      : "agent.json: no Workbench entries needed or written",
    `boss launch path: ouro acp-serve --agent ${agent} --workbench-mcp ${executablePath}`,
    "Workbench tools are injected per served turn; provider secrets stay in the agent vault.",
    ...(syncSummary ? [syncSummary] : []),
  ].join("\n")
  deps.writeStdout(message)
  return message
}

/** Why `ouro connect` changed nothing for an agent on ouro-v2. */
export function connectRefusal(code: "runs-on-v2" | "v1-only-flag" | "a2a-key-unsettled" | "v1-vault-unread" | "phone-secret-unclear" | "search-key-refused" | "sense-not-set-up" | "sense-not-working", message: string): Error {
  return Object.assign(new Error(message), { code })
}

async function executeConnect(
  command: Extract<ResolvedOuroCliCommand, { kind: "connect" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (runsOnV2(command.agent, deps)) return (await import("./connect-v2")).connectOnV2(command, deps)
  const onlyV2 = command.apiKeyFile !== undefined ? "--api-key-file" : command.serverUrl !== undefined ? "--server-url" : command.appId !== undefined ? "--app-id" : command.tenant !== undefined ? "--tenant" : command.mayWrite !== undefined ? "--may-write" : command.accountSid !== undefined ? "--account-sid" : command.number !== undefined ? "--number" : command.voice !== undefined ? "--voice" : command.speechModel !== undefined ? "--speech-model" : command.realtimeModel !== undefined ? "--realtime-model" : command.target === "a2a" ? undefined : command.port !== undefined ? "--port" : command.a2aPublicUrl !== undefined ? "--public-url" : undefined
  if (onlyV2) {
    throw Object.assign(new Error(`${onlyV2} works only for agents that run on ouro-v2, and ${command.agent} runs on v1. Without it, run: ouro connect ${command.target} --agent ${shellArg(command.agent)}`), { code: "usage" })
  }
  if (command.target === "providers") return executeConnectProviders(command.agent, deps)
  if (command.target === "perplexity" || command.target === "search") return executeConnectPerplexity(command.agent, deps)
  if (command.target === "embeddings") return executeConnectEmbeddings(command.agent, deps)
  if (command.target === "teams") return executeConnectTeams(command.agent, deps)
  if (command.target === "bluebubbles") return executeConnectBlueBubbles(command.agent, deps)
  if (command.target === "mail") return executeConnectMail(command.agent, deps, command)
  if (command.target === "voice") return executeConnectVoice(command.agent, deps)
  if (command.target === "a2a") return executeConnectA2A(command.agent, deps, { host: command.a2aHost, port: command.port, publicUrl: command.a2aPublicUrl })
  if (command.target === "telegram") return executeConnectTelegram(command.agent, deps)
  if (command.target === "workbench") return executeConnectWorkbench(command.agent, deps)

  const progress = createHumanCommandProgress(deps, "connect")
  let menu: string
  try {
    menu = await runCommandProgressPhase(
      progress,
      "checking current connections",
      () => buildConnectMenu(command.agent, deps, (message) => progress.updateDetail(message)),
      () => "checked",
    )
  } finally {
    progress.end()
  }
  const promptInput = deps.promptInput
  if (!promptInput) {
    const message = [
      menu.replace(/\nChoose \[1-9\] or type a name: $/, ""),
      "",
      `Run: ouro connect providers --agent ${command.agent}`,
      `Run: ouro connect perplexity --agent ${command.agent}`,
      `Run: ouro connect embeddings --agent ${command.agent}`,
      `Run: ouro connect teams --agent ${command.agent}`,
      `Run: ouro connect bluebubbles --agent ${command.agent}`,
      `Run: ouro connect mail --agent ${command.agent}`,
      `Run: ouro connect voice --agent ${command.agent}`,
      `Run: ouro connect a2a --agent ${command.agent}`,
      `Run: ouro connect workbench --agent ${command.agent}`,
    ].join("\n")
    deps.writeStdout(message)
    return message
  }
  const answer = connectMenuTarget(await promptInput(menu))
  if (answer === "providers") return executeConnectProviders(command.agent, deps)
  if (answer === "perplexity") return executeConnectPerplexity(command.agent, deps)
  if (answer === "embeddings") return executeConnectEmbeddings(command.agent, deps)
  if (answer === "teams") return executeConnectTeams(command.agent, deps)
  if (answer === "bluebubbles") return executeConnectBlueBubbles(command.agent, deps)
  if (answer === "mail") return executeConnectMail(command.agent, deps)
  if (answer === "voice") return executeConnectVoice(command.agent, deps)
  /* v8 ignore next -- direct `ouro connect a2a` covers behavior; interactive menu requires broader provider/vault readiness work @preserve */
  if (answer === "a2a") return executeConnectA2A(command.agent, deps)
  if (answer === "workbench") return executeConnectWorkbench(command.agent, deps)
  const message = "connect cancelled."
  deps.writeStdout(message)
  return message
}

function credentialPingConfig(record: ProviderCredentialRecord): Parameters<typeof pingProvider>[1] {
  return {
    ...record.credentials,
    ...record.config,
  } as unknown as Parameters<typeof pingProvider>[1]
}

function pingAttemptCount(result: PingResult): number | undefined {
  if (Array.isArray(result.attempts)) return result.attempts.length
  return undefined
}

async function readProviderCredentialRecord(
  agent: string,
  provider: AgentProvider,
  _deps: OuroCliDeps,
  options: { onProgress?: (message: string) => void } = {},
): Promise<{ ok: true; record: ProviderCredentialRecord } | { ok: false; reason: "missing" | "invalid" | "unavailable"; poolPath: string; error: string }> {
  const poolResult = await refreshProviderCredentialPool(agent, { ...options, providers: [provider] })
  if (poolResult.ok) {
    const existing = poolResult.pool.providers[provider]
    if (existing) return { ok: true, record: existing }
  } else if (poolResult.reason === "invalid" || poolResult.reason === "unavailable") {
    return { ok: false, reason: poolResult.reason, poolPath: poolResult.poolPath, error: poolResult.error }
  }

  return {
    ok: false,
    reason: "missing",
    poolPath: poolResult.poolPath,
    error: `no credentials stored for ${provider}`,
  }
}

function providerFacingKeyForLane(lane: ProviderLane): "humanFacing" | "agentFacing" {
  return lane === "inner" ? "agentFacing" : "humanFacing"
}

function providerConfigBinding(config: AgentConfig, lane: ProviderLane): { provider: AgentProvider; model: string } {
  const binding = config[providerFacingKeyForLane(lane)]
  return {
    provider: binding.provider,
    model: binding.model || getDefaultModelForProvider(binding.provider),
  }
}

function writeAgentProviderBinding(input: {
  agent: string
  lane: ProviderLane
  provider: AgentProvider
  model: string
  deps: OuroCliDeps
}): void {
  const facingKey = providerFacingKeyForLane(input.lane)
  const { configPath, config } = readAgentConfigForAgent(input.agent, input.deps.bundlesRoot, "unchecked")
  const nextConfig: AgentConfig = {
    ...config,
    [facingKey]: {
      ...config[facingKey],
      provider: input.provider,
      model: input.model,
    },
  }
  writeAgentConfigFile(configPath, nextConfig)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.provider_selection_updated",
    message: "updated provider selection in agent config",
    meta: { agent: input.agent, lane: input.lane, provider: input.provider, model: input.model, configPath },
  })
}

async function appendBundleSyncSummary(message: string, agent: string, deps: OuroCliDeps): Promise<string> {
  const syncSummary = await pushAgentBundleAfterCliMutation(agent, deps)
  return syncSummary ? [message, syncSummary].join("\n") : message
}

function notOnV2(agent: string, provider: AgentProvider): Error {
  return Object.assign(new Error(`${agent} runs on ouro-v2, which has no ${provider} provider. Pick one of: ${V2_PROVIDERS.join(", ")}. Nothing was changed.`), { code: "provider-not-on-v2" })
}

/** `ouro use` for an agent on ouro-v2, which tests the model, says what it did and picks the change up from its next turn. */
async function useOnV2(
  { agent, lane, provider, model, force }: Extract<ResolvedOuroCliCommand, { kind: "provider.use" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (!V2_PROVIDERS.includes(provider)) throw notOnV2(agent, provider)
  if (force) {
    throw Object.assign(new Error(`--force works only for agents on v1. ${agent} runs on ouro-v2, which moves a lane only to a model that answers a test request. Nothing was changed. Without it, run: ouro use --agent ${shellArg(agent)} --lane ${lane} --provider ${provider} --model ${shellArg(model)}`), { code: "v1-only-flag" })
  }
  const bundleRoot = agentBundleRoot(agent, deps)
  const args = ["models", "--use", model, "--lane", lane, "--provider", provider, "--bundle"]
  /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
  const exitCode = await (deps.runV2Command ?? runV2Command)("models", [...args, bundleRoot])
  if (exitCode === null) throw v2Missing(`${agent} runs on ouro-v2`, "its model wasn't changed")
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return ""
}

async function executeProviderUse(
  command: Extract<ResolvedOuroCliCommand, { kind: "provider.use" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (runsOnV2(command.agent, deps)) return useOnV2(command, deps)
  const progress = createHumanCommandProgress(deps, "provider use")
  const writeMessage = (message: string): string => {
    progress.end()
    deps.writeStdout(message)
    return message
  }
  const mismatch = getProviderModelMismatchMessage(command.provider, command.model)
  if (mismatch) {
    const defaultModel = getDefaultModelForProvider(command.provider)
    return writeMessage([
      mismatch,
      `Run \`ouro use --agent ${command.agent} --lane ${command.lane} --provider ${command.provider} --model ${defaultModel}\`.`,
    ].join("\n"))
  }
  try {
    progress.startPhase(`reading ${command.provider} credentials`)
    const credential = await readProviderCredentialRecord(command.agent, command.provider, deps, {
      onProgress: (message) => progress.updateDetail(message),
    })
    if (!credential.ok) {
      progress.completePhase(`reading ${command.provider} credentials`, credential.reason)
      if (!command.force) {
        const message = [
          `no credentials stored for ${command.provider}.`,
          `Run \`ouro auth --agent ${command.agent} --provider ${command.provider}\` first.`,
        ].join("\n")
        return writeMessage(message)
      }
      writeAgentProviderBinding({
        agent: command.agent,
        lane: command.lane,
        provider: command.provider,
        model: command.model,
        deps,
      })
      const message = await appendBundleSyncSummary(
        `forced ${command.agent} ${command.lane} to ${command.provider} / ${command.model}: failed (${credential.error})`,
        command.agent,
        deps,
      )
      return writeMessage(message)
    }

    progress.completePhase(`reading ${command.provider} credentials`, "found")
    progress.startPhase(`checking ${command.provider} / ${command.model}`)
    const pingResult = await pingProvider(command.provider, credentialPingConfig(credential.record), {
      model: command.model,
      attemptPolicy: { baseDelayMs: 0 },
      sleep: deps.sleep,
      ...createProviderPingProgressReporter(
        { provider: command.provider, model: command.model },
        (message) => progress.updateDetail(message),
      ),
    })
    const status = pingResult.ok ? "ready" : `failed (${pingResult.message})`
    progress.completePhase(`checking ${command.provider} / ${command.model}`, status)
    if (!pingResult.ok && !command.force) {
      const message = [
        `${command.agent} ${command.lane} ${command.provider} / ${command.model}: failed (${pingResult.message})`,
        `Fix credentials with \`ouro auth --agent ${command.agent} --provider ${command.provider}\` or force agent.json with \`ouro use --agent ${command.agent} --lane ${command.lane} --provider ${command.provider} --model ${command.model} --force\`.`,
      ].join("\n")
      return writeMessage(message)
    }

    writeAgentProviderBinding({
      agent: command.agent,
      lane: command.lane,
      provider: command.provider,
      model: command.model,
      deps,
    })
    const message = await appendBundleSyncSummary(
      `${command.force ? "forced " : ""}${command.agent} ${command.lane} ${command.provider} / ${command.model}: ${status}`,
      command.agent,
      deps,
    )
    emitNervesEvent({
      component: "daemon",
      event: "daemon.provider_use_completed",
      message: "provider use command completed",
      meta: { agent: command.agent, lane: command.lane, provider: command.provider, model: command.model, status: pingResult.ok ? "ready" : "failed" },
    })
    return writeMessage(message)
  } catch (error) {
    progress.end()
    throw error
  }
}

async function executeProviderCheck(
  command: Extract<ResolvedOuroCliCommand, { kind: "provider.check" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const progress = createHumanCommandProgress(deps, "provider check")
  const writeMessage = (message: string): string => {
    progress.end()
    deps.writeStdout(message)
    return message
  }
  try {
    const { config, configPath } = readAgentConfigForAgent(command.agent, deps.bundlesRoot, "checked")
    const agentRoot = path.dirname(configPath)
    const binding = providerConfigBinding(config, command.lane)
    progress.startPhase(`reading ${binding.provider} credentials`)
    const credential = await readProviderCredentialRecord(command.agent, binding.provider, deps, {
      onProgress: (message) => progress.updateDetail(message),
    })
    if (!credential.ok) {
      progress.completePhase(`reading ${binding.provider} credentials`, credential.reason)
      const message = [
        `${command.agent} ${command.lane} ${binding.provider} / ${binding.model}: unknown (${credential.error})`,
        `Run \`ouro auth --agent ${command.agent} --provider ${binding.provider}\` first.`,
      ].join("\n")
      deps.setExitCode?.(1)
      return writeMessage(message)
    }

    progress.completePhase(`reading ${binding.provider} credentials`, "found")
    progress.startPhase(`checking ${binding.provider} / ${binding.model}`)
    const pingResult = await pingProvider(binding.provider, credentialPingConfig(credential.record), {
      model: binding.model,
      attemptPolicy: { baseDelayMs: 0 },
      sleep: deps.sleep,
      ...createProviderPingProgressReporter(
        { provider: binding.provider, model: binding.model },
        (message) => progress.updateDetail(message),
      ),
    })
    const status = pingResult.ok ? "ready" : `failed (${pingResult.message})`
    progress.completePhase(`checking ${binding.provider} / ${binding.model}`, status)
    // A script reads the exit code, not the sentence.
    if (!pingResult.ok) deps.setExitCode?.(1)
    const attempts = pingAttemptCount(pingResult)
    const backup = !pingResult.ok && config.providerFallback?.length
      ? await (await import("./agent-config-check")).findProviderLaneBackup(
        command.agent, config, command.lane, pingResult,
        (provider, record, options) => pingProvider(provider, credentialPingConfig(record), options),
        { attemptPolicy: { baseDelayMs: 0 }, sleep: deps.sleep },
      )
      : undefined
    recordProviderLaneReadiness({
      agentRoot,
      agentName: command.agent,
      lane: command.lane,
      provider: binding.provider,
      model: binding.model,
      credentialRevision: credential.record.revision,
      status: pingResult.ok ? "ready" : "failed",
      checkedAt: new Date().toISOString(),
      ...(pingResult.ok ? {} : { error: pingResult.message }),
      ...(attempts === undefined ? {} : { attempts }),
      ...(backup ? { backup } : {}),
    })
    const message = `${command.agent} ${command.lane} ${binding.provider} / ${binding.model}: ${status}`
    emitNervesEvent({
      component: "daemon",
      event: "daemon.provider_check_completed",
      message: "provider check command completed",
      meta: { agent: command.agent, lane: command.lane, provider: binding.provider, model: binding.model, status: pingResult.ok ? "ready" : "failed" },
    })
    return writeMessage(message)
  /* v8 ignore start -- defensive rethrow: provider-check dependency failures are covered at the caller boundary @preserve */
  } catch (error) {
    progress.end()
    throw error
  }
  /* v8 ignore stop */
}

function renderProviderCredentialLine(agentName: string, credential: EffectiveProviderCredentialStatus): string {
  if (credential.status === "present") {
    const credentialFields = credential.credentialFields.length > 0 ? ` credentials: ${credential.credentialFields.join(", ")}` : " credentials: none"
    const configFields = credential.configFields.length > 0 ? ` config: ${credential.configFields.join(", ")}` : " config: none"
    return `credentials: present in vault (${credential.source}; ${credential.revision};${credentialFields};${configFields})`
  }
  if (credential.status === "invalid-pool") {
    return `credentials: vault unavailable (${credential.error}); repair: ${credential.repair.command}`
  }
  if (credential.status === "not-loaded") {
    return `credentials: not loaded in this process; run \`ouro provider refresh --agent ${agentName}\` to read the vault now`
  }
  return `credentials: missing; repair: ${credential.repair.command}`
}

async function executeProviderStatus(
  command: Extract<ResolvedOuroCliCommand, { kind: "provider.status" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const agentRoot = providerCliAgentRoot(command, deps)
  const progress = createHumanCommandProgress(deps, "provider status")
  try {
    const { config } = readAgentConfigForAgent(command.agent, deps.bundlesRoot, "checked")
    {
      const selectedProviders = [...new Set([
        config.humanFacing.provider,
        config.agentFacing.provider,
      ])]
      await runCommandProgressPhase(
        progress,
        "reading selected provider credentials",
        () => refreshProviderCredentialPool(command.agent, {
          providers: selectedProviders,
          onProgress: (message) => progress.updateDetail(message),
        }),
        (poolResult) => {
          if (!poolResult.ok) return poolResult.reason
          const summary = summarizeProviderCredentialPool(poolResult.pool)
          return summary.providers.map((provider) => provider.provider).join(", ") || "none stored"
        },
      )
    }
  } finally {
    progress.end()
  }
  const homeDir = providerCliHomeDir(deps)
  const lines = [`provider status: ${command.agent}`]
  for (const lane of ["outward", "inner"] as ProviderLane[]) {
    const resolved = resolveEffectiveProviderBinding({
      agentName: command.agent,
      agentRoot,
      homeDir,
      lane,
    })
    /* v8 ignore start -- defensive: provider status pre-validates agent.json before resolving lane details @preserve */
    if (!resolved.ok) {
      lines.push(`  ${lane}: unavailable`)
      lines.push(`    ${resolved.reason}: ${resolved.error}`)
      lines.push(`    repair: ${resolved.repair.command}`)
      continue
    }
    /* v8 ignore stop */
    const binding = resolved.binding
    lines.push(`  ${lane}: ${binding.provider} / ${binding.model} (${binding.source})`)
    lines.push(`    readiness: ${readinessLabel(binding.readiness)}`)
    lines.push(`    ${renderProviderCredentialLine(command.agent, binding.credential)}`)
    for (const warning of binding.warnings) {
      lines.push(`    warning: ${warning.message}`)
    }
  }
  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

async function executeProviderRefresh(
  command: Extract<ResolvedOuroCliCommand, { kind: "provider.refresh" }>,
  deps: OuroCliDeps,
): Promise<string> {
  if (command.agent === "SerpentGuide") {
    const message = "SerpentGuide has no persistent provider credentials to refresh. Hatch bootstrap uses selected credentials in memory only."
    deps.writeStdout(message)
    return message
  }

  if (runsOnV2(command.agent, deps)) return refreshOnV2(command.agent, deps)

  const progress = createHumanCommandProgress(deps, "provider refresh")
  progress.startPhase("refreshing provider credentials")
  let pool: Awaited<ReturnType<typeof refreshProviderCredentialPool>>
  try {
    pool = await refreshProviderCredentialPool(command.agent, {
      onProgress: (message) => progress.updateDetail(message),
    })
  } catch (error) {
    progress.end()
    throw error
  }
  const lines: string[] = []
  if (pool.ok) {
    const summary = summarizeProviderCredentialPool(pool.pool)
    lines.push(`refreshed in-memory provider credentials for ${command.agent}`)
    lines.push(`providers: ${summary.providers.map((provider) => provider.provider).join(", ") || "none"}`)
    progress.completePhase("refreshing provider credentials", summary.providers.map((provider) => provider.provider).join(", ") || "none")
  } else {
    progress.end()
    lines.push(`provider credential refresh failed for ${command.agent}: ${pool.error}`)
    lines.push(vaultUnlockReplaceRecoverFix(command.agent, "Then retry 'ouro provider refresh'."))
    const message = lines.join("\n")
    deps.writeStdout(message)
    return message
  }

  const reload = await runCommandProgressPhase(
    progress,
    `applying change to running ${command.agent}`,
    () => applyRuntimeChangeToRunningAgent(
      command.agent,
      deps,
      (message) => progress.updateDetail(message),
      { skipRestartConfigCheck: true },
    ),
    (result) => result,
  )
  progress.end()
  lines.push(`running agent: ${reload}`)

  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

/** Reads a secret from a file (or /dev/stdin) so it never appears in argv. */
function readSecretValueFile(flag: string, filePath: string): string {
  let raw: string
  try {
    const bytes = fs.readFileSync(filePath)
    // Windows PowerShell's `>` writes UTF-16, which starts with these two bytes.
    raw = bytes.toString(bytes[0] === 0xff && bytes[1] === 0xfe ? "utf16le" : "utf8")
  } catch (error) {
    /* v8 ignore next -- fs.readFileSync only throws Error objects @preserve */
    throw new Error(`could not read ${flag} ${filePath}: ${error instanceof Error ? error.message : String(error)}`)
  }
  const value = raw.trim()
  if (!value) throw new Error(`${flag} ${filePath} is empty.`)
  return value
}
function readApiKeyFile(filePath: string): string { return readSecretValueFile("--api-key-file", filePath) }

/** The key ouro-v2 uses for each provider it doesn't sign in to. */
const V2_API_KEYS: Partial<Record<AgentProvider, string>> = {
  anthropic: "Anthropic API key",
  "openai-codex": "OpenAI API key",
  minimax: "MiniMax API key",
}

/** A provider's credential as ouro-v2 takes it on stdin: the key itself, or GitHub Copilot's sign-in as JSON. */
function asV2Credential(provider: AgentProvider, credentials: HatchCredentialsInput): string {
  return V2_API_KEYS[provider] ? credentials.apiKey! : JSON.stringify({ githubToken: credentials.githubToken, baseUrl: credentials.baseUrl })
}

/** What a command that needs a credential for ouro-v2 says when it can't get one. */
interface V2CredentialWords {
  /** "ada runs on ouro-v2" */
  who: string
  /** The command that takes a key without a terminal. */
  withKey: string
}

const isClaudeSignIn = (provider: AgentProvider, key: string): boolean => provider === "anthropic" && key.startsWith("sk-ant-oat")

function refuseClaudeSignIn(provider: AgentProvider, key: string, { who, withKey }: V2CredentialWords): void {
  if (!isClaudeSignIn(provider, key)) return
  throw Object.assign(new Error(`That is a Claude sign-in token, which works only for agents on v1. ${who}, which uses an API key from console.anthropic.com. Nothing was changed. With the key, run: ${withKey}`), { code: "usage" })
}

/** Reads a key from the file named, or asks for it at a hidden prompt. */
export async function askForKey(ask: { question: string; noTerminal: string; keyFile?: string }, deps: OuroCliDeps): Promise<string> {
  if (!ask.keyFile && (!deps.promptSecret || !canAskPerson(deps))) throw needsTerminal(ask.noTerminal)
  const key = ask.keyFile ? readApiKeyFile(ask.keyFile) : (await deps.promptSecret!(ask.question)).trim()
  if (!key) throw new Error("No key was typed, so nothing was changed.")
  return key
}

/** Asks the person for a provider's API key, or signs them in to GitHub Copilot. */
async function askV2Credential(agent: string, provider: AgentProvider, words: V2CredentialWords, deps: OuroCliDeps, apiKeyFile?: string): Promise<HatchCredentialsInput> {
  const keyName = V2_API_KEYS[provider]
  if (keyName) {
    const apiKey = await askForKey({
      question: `${keyName}: `,
      noTerminal: `${words.who}, which uses your ${keyName}, and there is no terminal to type it in unseen. Put it in a file or pipe it in, and run: ${words.withKey}`,
      keyFile: apiKeyFile,
    }, deps)
    refuseClaudeSignIn(provider, apiKey, words)
    return { apiKey }
  }
  /* v8 ignore next -- production default: tests stand in for the sign-in @preserve */
  const signIn = deps.collectAuthCredentials ?? (async (input) => (await import("../auth/auth-flow")).collectRuntimeAuthCredentials(input, {}))
  const progress = createHumanCommandProgress(deps, "auth")
  progress.startPhase(`signing in to ${provider}`)
  try {
    const credentials = await signIn({
      agentName: agent,
      provider,
      promptInput: deps.promptInput,
      promptSecret: deps.promptSecret,
      onProgress: (message) => progress.updateDetail(message),
    })
    progress.completePhase(`signing in to ${provider}`, "signed in")
    return credentials
  } finally {
    // ouro-v2 prints next, on the lines this view redraws.
    progress.end()
  }
}

/** Gets a provider's credential, saves it in the agent's vault and has ouro-v2 keep it on this machine and tell the running agent. */
async function authOnV2(
  { agent, provider, apiKeyFile, baseUrl }: { agent: string; provider: AgentProvider; apiKeyFile?: string; baseUrl?: string },
  deps: OuroCliDeps,
): Promise<string> {
  if (!V2_PROVIDERS.includes(provider)) throw notOnV2(agent, provider)
  if (baseUrl) {
    throw Object.assign(new Error(`--base-url works only for agents on v1. ${agent} runs on ouro-v2, which talks to Anthropic itself. Nothing was changed. Without it, run: ouro auth --agent ${shellArg(agent)} --provider ${provider} --api-key-file ${shellArg(apiKeyFile!)}`), { code: "v1-only-flag" })
  }
  const words = { who: `${agent} runs on ouro-v2`, withKey: `ouro auth --agent ${shellArg(agent)} --provider ${provider} --api-key-file <path, or /dev/stdin>` }
  await keepOnV2(agent, provider, await askV2Credential(agent, provider, words, deps, apiKeyFile), deps)
  return ""
}

/** Saves a credential in the agent's vault, when it has one, and has ouro-v2 keep it on this machine. False when ouro-v2 refused it. */
async function keepOnV2(agent: string, provider: AgentProvider, credentials: HatchCredentialsInput, deps: OuroCliDeps, inVault = false): Promise<boolean> {
  // The vault first: it is where a credential lasts, and what ouro-v2 reads where this machine's keychain can't be written.
  let vault: "saved" | "none" | Error = inVault ? "saved" : "none"
  if (!inVault && readAgentConfigForAgent(agent, deps.bundlesRoot, "unchecked").config.vault) {
    try {
      /* v8 ignore next -- production default: tests stand in for the vault @preserve */
      await (deps.storeAuthCredentials ?? (await import("../auth/auth-flow")).storeProviderCredentials)(agent, provider, credentials)
      vault = "saved"
    } catch (error) {
      // Saved, though this process couldn't read it back, is still saved.
      vault = (error as { stored?: boolean }).stored ? "saved" : error as Error
    }
  }
  // Take an already saved credential from the vault without writing its shared record twice.
  let refused = false
  if (vault === "saved") {
    await runOnV2(agent, "auth", v2AuthArgs(provider, "new-in-vault"), "the credential is only in the agent's vault", { ...deps, setExitCode: () => { refused = true } })
    // ouro opens vaults that ouro-v2 can't, such as one with two-step login, and an older ouro-v2 reads only Copilot's there.
    if (refused) deps.writeStdout(`ouro-v2 couldn't use the copy in ${agent}'s vault, so ouro is giving it the credential directly.`)
  }
  if (vault !== "saved" || refused) {
    refused = false
    const watched: OuroCliDeps = { ...deps, setExitCode: (code) => { refused = true; deps.setExitCode?.(code) } }
    await runOnV2(agent, "auth", v2AuthArgs(provider, "stdin"), vault === "saved" ? "the credential is only in the agent's vault" : "the credential wasn't saved", watched, asV2Credential(provider, credentials))
  }
  if (vault instanceof Error) {
    const unless = refused ? "Once" : "Unless ouro-v2 saved a copy there just now, once"
    deps.writeStdout(`ouro couldn't save this credential in ${agent}'s vault: ${vault.message}\n${unless} the vault opens (${ouroCommand(deps)} vault unlock --agent ${shellArg(agent)}), run ${ouroCommand(deps)} auth --agent ${shellArg(agent)} --provider ${provider} to save it there.`)
  } else if (refused && vault === "saved") {
    deps.writeStdout(`The credential is saved in ${agent}'s vault, but ouro-v2 couldn't keep it on this machine. Once that is fixed, run: ${ouroCommand(deps)} auth --agent ${shellArg(agent)} --provider ${provider}`)
  }
  return !refused
}

/** Take each configured provider's current vault copy once, even when both lanes use it. */
async function refreshOnV2(agent: string, deps: OuroCliDeps): Promise<string> {
  // The engine also takes provider names that `ouro auth` doesn't offer.
  const { config } = readAgentConfigForAgent(agent, deps.bundlesRoot, "unchecked")
  const supported = new Set([...V2_PROVIDERS, "openai", "openai-compat", "copilot"])
  const providers = new Set<string>()
  const add = (provider: unknown) => {
    if (provider === "synthetic") return
    if (typeof provider !== "string" || !supported.has(provider)) {
      throw Object.assign(new Error(`Can't refresh ${agent}: check the provider names in agent.json. Nothing was changed.`), { code: "provider-not-on-v2" })
    }
    providers.add(provider)
  }
  add(config.humanFacing?.provider)
  if (config.agentFacing) add(config.agentFacing.provider)
  // v2's fallback chains are per lane, unlike v1's flat list.
  const fallback: unknown = config.providerFallback
  if (isJsonRecord(fallback) && fallback.enabled !== false) {
    for (const lane of ["outward", "inner"]) {
      const chain = fallback[lane] ?? (isJsonRecord(fallback.chains) && fallback.chains[lane])
      if (!Array.isArray(chain)) continue
      for (const entry of chain) {
        if (isJsonRecord(entry) && typeof entry.model === "string" && entry.model.trim()) add(entry.provider)
      }
    }
  }
  if (config.vault) {
    for (const provider of providers) {
      await runOnV2(agent, "auth", v2AuthArgs(provider, "vault"), "its credentials weren't refreshed", deps)
    }
    return ""
  }
  const message = [
    `Nothing to refresh: ${agent} has no vault configured in agent.json.`,
    ...Array.from(providers, (provider) => `To replace it, run: ${ouroCommand(deps)} auth --agent ${shellArg(agent)} --provider ${provider}${(V2_PROVIDERS as readonly string[]).includes(provider) ? "" : " --credential-stdin"}`),
  ].join("\n")
  deps.writeStdout(message)
  return message
}

/** Tests what an ouro-v2 agent uses: each lane's models, or one provider's, with the credential ouro-v2 reads. */
async function testOnV2(agent: string, { lane, provider }: { lane?: ProviderLane; provider?: AgentProvider }, deps: OuroCliDeps): Promise<string> {
  if (provider && !V2_PROVIDERS.includes(provider)) throw notOnV2(agent, provider)
  const args = ["--test", ...(lane ? ["--lane", lane] : []), ...(provider ? ["--provider", provider] : [])]
  const what = lane ? `the ${lane} lane` : provider ? `access to ${provider}` : "both lanes' models"
  deps.writeStderr?.(`${agent}: checking ${what}...`)
  return runOnV2(agent, "models", args, "its models weren't tested", deps)
}

async function executeAuthRun(
  command: Extract<ResolvedOuroCliCommand, { kind: "auth.run" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const provider = command.provider ?? readAgentConfigForAgent(command.agent, deps.bundlesRoot, "checked").config.humanFacing.provider
  if (command.apiKeyFile && provider === "github-copilot") {
    throw Object.assign(new Error(`github-copilot has no API key: it uses a GitHub sign-in. Nothing was changed. Run: ouro auth --agent ${shellArg(command.agent)} --provider github-copilot`), { code: "usage" })
  }
  if (runsOnV2(command.agent, deps)) return authOnV2({ ...command, provider }, deps)
  if (command.apiKeyFile && provider !== "anthropic") {
    throw Object.assign(new Error(`${command.agent} runs on v1, where --api-key-file is only for --provider anthropic. Nothing was changed. Without it, run: ouro auth --agent ${shellArg(command.agent)} --provider ${provider}`), { code: "usage" })
  }
  const apiKey = command.apiKeyFile ? readApiKeyFile(command.apiKeyFile) : undefined
  /* v8 ignore next -- tests always inject runAuthFlow; default is for production @preserve */
  const authRunner = deps.runAuthFlow ?? (await import("../auth/auth-flow")).runRuntimeAuthFlow
  const progress = createHumanCommandProgress(deps, "auth")
  progress.startPhase(`authenticating ${provider}`)
  let result: Awaited<ReturnType<typeof authRunner>>
  try {
    result = await authRunner({
      agentName: command.agent,
      provider,
      promptInput: deps.promptInput,
      promptSecret: deps.promptSecret,
      onProgress: (message) => progress.updateDetail(message),
      ...(apiKey ? { apiKey } : {}),
      ...(command.baseUrl ? { baseUrl: command.baseUrl } : {}),
    })
  } catch (error) {
    progress.end()
    throw error
  }
  progress.completePhase(`authenticating ${provider}`, "credentials stored")
  // Behavior: ouro auth stores credentials only; `ouro use` selects the active provider/model lane.

  // Verify the credentials actually work by pinging the provider.
  let verificationStatus = "not checked"
  /* v8 ignore start -- integration: real API ping after auth @preserve */
  try {
    progress.startPhase(`verifying ${provider}`)
    const credential = await readProviderCredentialRecord(command.agent, provider, deps, {
      onProgress: (message) => progress.updateDetail(message),
    })
    verificationStatus = credential.ok
      ? await verifyProviderCredentials(provider, {
        [provider]: { ...credential.record.config, ...credential.record.credentials },
      }, {
        sleep: deps.sleep,
        ...createProviderPingProgressReporter(
          { provider },
          (message) => progress.updateDetail(message),
        ),
      })
      : `stored but could not be re-read from vault (${credential.error})`
    progress.completePhase(`verifying ${provider}`, verificationStatus)
  } catch (error) {
    // Verification failure is non-blocking — credentials were saved regardless.
    verificationStatus = `skipped (${error instanceof Error ? error.message : String(error)})`
    progress.completePhase(`verifying ${provider}`, verificationStatus)
  }
  /* v8 ignore stop */
  progress.end()
  return writeCommandOutcome(deps, {
    title: "Provider auth",
    subtitle: `${command.agent} just refreshed ${provider}.`,
    summary: `${command.agent} can now use ${provider} when this lane is selected.`,
    sections: [
      {
        title: "What changed",
        lines: [
          `Stored in: ${result.credentialPath}`,
          `Provider: ${provider}`,
          `Live check: ${verificationStatus}`,
          "secret was not printed",
        ],
      },
      {
        title: "Next moves",
        lines: [
          `Choose it for a lane with ouro use --agent ${command.agent} --lane <outward|inner> --provider ${provider} --model <model>.`,
          `Double-check it any time with ouro auth verify --agent ${command.agent} --provider ${provider}.`,
        ],
      },
    ],
    fallbackLines: [result.message],
  })
}

async function readinessReportForAgent(agent: string, deps: OuroCliDeps): Promise<AgentReadinessReport> {
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  try {
    const result = await checkAgentProviderHealth(agent, bundlesRoot, deps)
    if (result.ok) {
      return { agent, ok: true, issues: [] }
    }
    if (result.vaultUnlockRejected) {
      // A cached rejection can include its own, unquoted command. Give one safe set of steps.
      const name = shellArg(agent)
      const issue = genericReadinessIssue({
        summary: `${agent}: the vault rejected the unlock secret saved on this machine.`,
        fix: `Run \`ouro vault unlock --agent ${name}\` with the current secret. If you lost it, create an empty replacement vault: \`ouro vault replace --agent ${name}\`.`,
      })
      return { agent, ok: false, issues: [issue] }
    }
    else {
      const issue = result.issue ?? genericReadinessIssue({
        summary: result.error ?? `${agent} is not ready.`,
        ...(result.fix ? { fix: result.fix } : {}),
      })
      return { agent, ok: false, issues: [issue] }
    }
  } catch (error) {
    return {
      agent,
      ok: false,
      issues: [genericReadinessIssue({
        summary: `${agent} readiness check failed.`,
        detail: error instanceof Error ? error.message : String(error),
        fix: "Run 'ouro doctor' for diagnostics, then retry 'ouro repair'.",
      })],
    }
  }
}

async function executeReadinessRepairAction(
  agent: string,
  action: RepairAction,
  deps: OuroCliDeps,
): Promise<void> {
  if (action.kind === "vault-create") {
    await executeVaultCreate({ kind: "vault.create", agent }, deps)
    return
  }
  if (action.kind === "vault-unlock") {
    await executeVaultUnlock({ kind: "vault.unlock", agent }, deps)
    return
  }
  if (action.kind === "vault-replace") {
    await executeVaultReplace({ kind: "vault.replace", agent }, deps)
    return
  }
  if (action.kind === "provider-auth") {
    await executeAuthRun({ kind: "auth.run", agent, provider: action.provider }, deps)
    await executeProviderRefresh({ kind: "provider.refresh", agent }, deps)
    return
  }
  deps.writeStdout(`manual step for ${agent}: ${action.command}`)
}

async function executeRepair(
  command: Extract<OuroCliCommand, { kind: "repair" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const { v2RepairLine, v2RepairScope, v2StoppedLine } = await import("./v2-lifecycle")
  const v2 = v2RepairScope(command.agent, deps)
  const v2Named = command.agent !== undefined && v2.repair.length > 0
  const agents = command.agent
    ? [command.agent]
    : await listCliAgents(deps)
  const v1Agents = v2Named ? [] : [...new Set(agents)].filter((agent) => !runsOnV2(agent, deps))
  const lines: string[] = []
  const repairDeps: OuroCliDeps = {
    ...deps,
    writeStdout: (text: string) => {
      lines.push(text)
      deps.writeStdout(text)
    },
  }

  if (v1Agents.length + v2.repair.length + v2.skipped.length === 0) {
    const message = "no agents found to repair."
    repairDeps.writeStdout(message)
    return message
  }

  else {
    const reports = await Promise.all(v1Agents.map((agent) => {
      deps.writeStderr?.(`${agent}: checking setup and provider access...`)
      return readinessReportForAgent(agent, repairDeps)
    }))
    for (const report of reports) {
      if (report.ok) {
        repairDeps.writeStdout(`${report.agent}: ready`)
      }
    }
    const promptInput = canAskPerson(deps) ? deps.promptInput : undefined
    await runGuidedReadinessRepair(reports, {
      promptInput,
      writeStdout: repairDeps.writeStdout,
      runRepairAction: async (agentName, action) => executeReadinessRepairAction(agentName, action, repairDeps),
      isTTY: deps.isTTY ?? process.stdout.isTTY === true,
      stdoutColumns: deps.stdoutColumns ?? process.stdout.columns,
    })
    for (const why of v2.skipped) repairDeps.writeStdout(why)
    // Last, so ouro-v2 not being installed doesn't keep the v1 agents from being repaired.
    const failed: number[] = []
    if (!promptInput && reports.some((report) => !report.ok)) failed.push(3)
    for (const agent of v2.repair) {
      const { name, bundleRoot } = agent
      if (v2.repair.length + v1Agents.length > 1) repairDeps.writeStdout(`${name}:`)
      deps.writeStderr?.(`${name}: repairing setup and checking models and senses...`)
      const line = v2RepairLine(bundleRoot)
      /* v8 ignore next -- production default: tests stand in for ouro-v2 @preserve */
      const exitCode = await (deps.runV2Command ?? runV2Command)("doctor", line)
      if (exitCode === null) throw v2Missing(`${name} runs on ouro-v2`, "it was not checked or repaired")
      if (exitCode !== 0) failed.push(exitCode)
      const stopped = await v2StoppedLine(agent, deps)
      if (stopped === null) continue
      repairDeps.writeStdout(stopped)
      failed.push(3)
    }
    // ouro-v2 exits 3 when it did its work and something is left to do; any other code is a repair that didn't run.
    if (failed.length > 0) deps.setExitCode?.(failed.find((code) => code !== 3) ?? 3)
    return lines.join("\n")
  }
}

function readinessReportsFromDegraded(degraded: DegradedAgent[]): AgentReadinessReport[] {
  return degraded.map((entry) => ({
    agent: entry.agent,
    ok: false,
    issues: [readinessIssueFromDegraded(entry)],
  }))
}

function degradedEntrySignature(entry: DegradedAgent): string {
  const issue = readinessIssueFromDegraded(entry)
  return JSON.stringify({
    agent: entry.agent,
    kind: issue.kind,
    summary: issue.summary,
    detail: issue.detail ?? "",
    actions: issue.actions.map((action) => `${action.kind}:${action.command}:${action.executable === false ? "manual" : "run"}`),
  })
}

function mergeRemainingDegraded(
  untouched: DegradedAgent[],
  rechecked: DegradedAgent[],
): DegradedAgent[] {
  const byAgent = new Map<string, DegradedAgent>()
  for (const entry of untouched) byAgent.set(entry.agent, entry)
  for (const entry of rechecked) byAgent.set(entry.agent, entry)
  return [...byAgent.values()]
}

async function runReadinessRepairForDegraded(
  degraded: DegradedAgent[],
  deps: OuroCliDeps,
): Promise<{ repairsAttempted: boolean; remainingDegraded: DegradedAgent[] }> {
  let current = degraded
  let repairsAttempted = false

  for (let pass = 0; pass < 3; pass += 1) {
    const attemptedAgents = new Set<string>()
    const result = await runGuidedReadinessRepair(readinessReportsFromDegraded(current), {
      promptInput: deps.promptInput,
      writeStdout: deps.writeStdout,
      isTTY: deps.isTTY ?? process.stdout.isTTY === true,
      stdoutColumns: deps.stdoutColumns ?? process.stdout.columns,
      onActionAttempted: (agentName) => {
        attemptedAgents.add(agentName)
      },
      runRepairAction: async (agentName, action) => executeReadinessRepairAction(agentName, action, deps),
    })
    if (!result.repairsAttempted) {
      return { repairsAttempted, remainingDegraded: current }
    }
    repairsAttempted = true
    /* v8 ignore next -- onActionAttempted runs before any runnable repair action, so repairsAttempted implies at least one attempted agent @preserve */
    if (attemptedAgents.size === 0) {
      return { repairsAttempted, remainingDegraded: current }
    }

    const previousByAgent = new Map<string, string>()
    for (const entry of current) {
      if (attemptedAgents.has(entry.agent)) {
        previousByAgent.set(entry.agent, degradedEntrySignature(entry))
      }
    }
    const untouched = current.filter((entry) => !attemptedAgents.has(entry.agent))
    const rechecked = await checkAgentProviders(deps, [...attemptedAgents])
    const remaining = mergeRemainingDegraded(untouched, rechecked)
    if (remaining.length === 0) {
      return { repairsAttempted, remainingDegraded: remaining }
    }

    const nextPrompt = rechecked.filter((entry) => previousByAgent.get(entry.agent) !== degradedEntrySignature(entry))
    if (nextPrompt.length === 0) {
      return { repairsAttempted, remainingDegraded: remaining }
    }
    current = nextPrompt
  }

  return { repairsAttempted, remainingDegraded: current }
}

// ── System setup ──

async function registerOuroBundleTypeNonBlocking(deps: OuroCliDeps): Promise<void> {
  const registerOuroBundleType = deps.registerOuroBundleType
  if (!registerOuroBundleType) return
  try {
    await Promise.resolve(registerOuroBundleType())
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.ouro_uti_register_error",
      message: "failed .ouro UTI registration from CLI flow",
      meta: { error: error instanceof Error ? error.message : String(error) },
    })
  }
}

export function writeVersionIntentWithRecoveryLauncher(deps: OuroCliDeps, intent: VersionIntent): void {
  if (!deps.writeVersionIntent) return
  if (!deps.installOuroCommand) {
    throw new Error("cannot change Ouro version intent without a verified recovery launcher: installer unavailable")
  }
  let installResult: ReturnType<NonNullable<OuroCliDeps["installOuroCommand"]>>
  try {
    installResult = deps.installOuroCommand()
  } catch (error) {
    throw new Error(
      `cannot change Ouro version intent without a verified recovery launcher: ${error instanceof Error ? error.message : String(error)}`,
    )
  }
  if (!installResult.scriptPath) {
    throw new Error(
      `cannot change Ouro version intent without a verified recovery launcher: ${installResult.skippedReason ?? "installation was not verified"}`,
    )
  }
  deps.writeVersionIntent(intent)
}

/**
 * Installs or refreshes the hourly updater and says what happened. Call it after an update pass, so the updater's first
 * run (RunAtLoad) does not race that pass for the update lock. "asked" also says when there is nothing to install here.
 */
export function updaterAgentLine(deps: OuroCliDeps, detail?: "asked" | "unattended"): string | null {
  if (!deps.ensureUpdaterAgent) return null
  try {
    const agent = deps.ensureUpdaterAgent()
    if (agent === "installed") return "unattended updater: installed (runs hourly and at login)"
    if (agent === "written-reload-pending") return "unattended updater: refreshed; reloads on the next interactive run"
    if (agent === "left-to-ouro-v2" && detail) return "unattended updater: ouro-v2's hourly update job updates `ouro` here, so none of its own was installed"
    return agent === null && detail === "asked" ? "unattended updater: not available on this platform" : null
  } catch (error) {
    return `unattended updater: could not install: ${error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error)}`
  }
}

async function executeSelfUpdate(command: SelfUpdateCliCommand, deps: OuroCliDeps): Promise<string> {
  if (!deps.runSelfUpdate) {
    return returnCliFailure(deps, "self-update is not available in this runtime")
  }
  const held = command.unattended ? deps.readMacUpdates?.() : null
  if (held?.by === "held") {
    const message = `self-update: held: \`autoUpdate\` is off for ${held.heldBy}; \`ouro update\` updates by hand`
    deps.writeStdout(message)
    return message
  }
  const result = await deps.runSelfUpdate()
  const lines = [`self-update: ${result.outcome}: ${result.summary}`]
  const updater = updaterAgentLine(deps, command.unattended ? "unattended" : "asked")
  if (updater) lines.push(updater)
  const message = lines.join("\n")
  if (SELF_UPDATE_FAILURE_OUTCOMES.has(result.outcome)) {
    return returnCliFailure(deps, message)
  }
  deps.writeStdout(message)
  return message
}

async function executeHostSelfUpdate(
  command: Extract<OuroCliCommand, { kind: "self-update.enable" } | { kind: "self-update.disable" } | { kind: "self-update.status" }>,
  deps: OuroCliDeps,
): Promise<string> {
  const host = deps.hostSelfUpdate
  if (!host) return returnCliFailure(deps, "self-update settings are not available in this runtime")
  const { DEFAULT_SELF_UPDATE_MIN_MEM_AVAILABLE_MB, DEFAULT_SELF_UPDATE_RESERVE_MB, renderHostSelfUpdateConfig } = await import("../versioning/host-self-update")
  const current = host.read()
  if (command.kind !== "self-update.status") {
    const next = command.kind === "self-update.enable"
      ? {
        schemaVersion: 1 as const,
        enabled: true,
        lean: command.full !== true,
        minMemAvailableMb: command.minMemAvailableMb ?? DEFAULT_SELF_UPDATE_MIN_MEM_AVAILABLE_MB,
        reserveMb: command.reserveMb ?? DEFAULT_SELF_UPDATE_RESERVE_MB,
        ...(command.keepVersions !== undefined ? { keepVersions: command.keepVersions } : {}),
      }
      : {
        schemaVersion: 1 as const, enabled: false, lean: current?.lean ?? true,
        minMemAvailableMb: current?.minMemAvailableMb ?? DEFAULT_SELF_UPDATE_MIN_MEM_AVAILABLE_MB,
        reserveMb: current?.reserveMb ?? DEFAULT_SELF_UPDATE_RESERVE_MB,
        ...(current?.keepVersions !== undefined ? { keepVersions: current.keepVersions } : {}),
      }
    host.write(next)
  }
  const macUpdates = command.kind === "self-update.status" ? deps.readMacUpdates?.() ?? null : null
  if (macUpdates) {
    const { renderMacUpdates } = await import("../versioning/mac-updates")
    const message = renderMacUpdates(macUpdates)
    deps.writeStdout(message)
    return message
  }
  const lines = [renderHostSelfUpdateConfig(command.kind === "self-update.status" ? current : host.read())]
  if (process.platform === "darwin") lines.push("(on macOS the launchd updater runs updates; this setting is for hosts without it)")
  const message = lines.join("\n")
  deps.writeStdout(message)
  return message
}

function withVersionDrift(message: string, json: boolean, deps: OuroCliDeps, running: string | null): string {
  if (!deps.getCurrentCliVersion || !deps.readVersionIntent) return message
  const currentVersion = deps.getCurrentCliVersion()
  let recorded: string | null
  try {
    recorded = deps.readVersionIntent()?.targetVersion ?? null
  } catch (error) {
    recorded = error instanceof Error ? error.message : String(error)
  }
  if (recorded === currentVersion && (!running || running === currentVersion)) return message
  if (json) return JSON.stringify({ ...JSON.parse(message), versionDrift: { running, currentVersion, recorded } }, null, 2)
  return `${message}\nVersion mismatch: running ${running ?? "unknown"}; CurrentVersion ${currentVersion ?? "missing"}; recorded in version-intent.json: ${recorded ?? "missing"}.`
}

function withUpdateStatusLine(message: string, deps: Pick<OuroCliDeps, "readUpdateStatusLine">): string {
  let line: string | null = null
  try {
    line = deps.readUpdateStatusLine?.() ?? null
  } catch {
    line = null
  }
  return line ? `${message}\n\n${line}` : message
}

async function performSystemSetup(deps: OuroCliDeps, skipGlobalWrapper = false): Promise<void> {
  // Install ouro command to PATH (non-blocking)
  if (deps.installOuroCommand) {
    try {
      const installResult = deps.installOuroCommand()
      /* v8 ignore next -- old-launcher repair hint: fires when stale ~/.local/bin/ouro is fixed @preserve */
      if (installResult.repairedOldLauncher) {
        deps.writeStdout("repaired stale ouro launcher at ~/.local/bin/ouro")
      }
      if (installResult.repairedShadowedLauncherPath) {
        deps.writeStdout(`updated stale ouro launcher at ${installResult.repairedShadowedLauncherPath}`)
      }
      if (installResult.pathResolution?.status === "shadowed") {
        deps.writeStdout(
          `fix ouro PATH: ${installResult.pathResolution.detail}; ` +
          `fix: ${installResult.pathResolution.remediation}`,
        )
      }
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.system_setup_ouro_cmd_error",
        message: "failed to install ouro command to PATH",
        meta: { error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error) },
      })
    }
  }

  // Self-healing: ensure current version is installed in ~/.ouro-cli/ layout.
  // Handles the case where the wrapper exists but CurrentVersion is missing
  // (e.g., first run after migration from old npx wrapper).
  if (deps.ensureCurrentVersionInstalled) {
    try {
      await deps.ensureCurrentVersionInstalled()
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.system_setup_version_install_error",
        message: "failed to ensure current version installed",
        meta: { error: error instanceof Error ? error.message : /* v8 ignore next -- defensive @preserve */ String(error) },
      })
    }
  }

  if (!skipGlobalWrapper && deps.syncGlobalOuroBotWrapper) {
    try {
      await Promise.resolve(deps.syncGlobalOuroBotWrapper())
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.system_setup_ouro_bot_wrapper_error",
        message: "failed to sync global ouro.bot wrapper",
        meta: { error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error) },
      })
    }
  }

  // Ensure skill-management skill is available
  if (deps.ensureSkillManagement) {
    try {
      await deps.ensureSkillManagement()
    /* v8 ignore start -- defensive: ensureSkillManagement handles its own errors internally @preserve */
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.system_setup_skill_management_error",
        message: "failed to ensure skill-management skill",
        meta: { error: error instanceof Error ? error.message : String(error) },
      })
    }
    /* v8 ignore stop */
  }

  // Keep the unattended updater installed so updates do not depend on the daemon.
  if (deps.ensureUpdaterAgent) {
    try {
      deps.ensureUpdaterAgent()
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.system_setup_updater_agent_error",
        message: "failed to install the unattended updater launch agent",
        meta: { error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error) },
      })
    }
  }

  // Register .ouro bundle type (UTI on macOS)
  await registerOuroBundleTypeNonBlocking(deps)
}

// ── Friend command execution ──

async function executeFriendCommand(command: FriendCliCommand, store: FriendStore, paths: { agentRoot: string; friendsDir: string }): Promise<string> {
  if (command.kind === "friend.linkCode") return executeFriendLinkCode(command, store, paths.agentRoot)
  if (command.kind === "friend.merge") {
    const result = await mergeFriends({
      store,
      friendsDir: paths.friendsDir,
      targetId: command.targetId,
      sourceIds: command.sourceIds,
      actor: "cli:friend-merge",
      reason: "owner merged records from the CLI",
      dryRun: !command.apply,
    })
    if (!result.ok) return `error: ${result.message}`
    return renderFriendMerge(result.target, result.retired.map((retired) => retired.friendId), result.preservedNoteKeys, result.addedExternalIds, result.dryRun)
  }
  if (command.kind === "friend.dedupe") {
    const result = await dedupeFriends({ store, friendsDir: paths.friendsDir, actor: "cli:friend-dedupe", dryRun: !command.apply })
    if (result.groups.length === 0) return "no duplicate friend records found"
    const blocks = result.groups.map((group) => renderFriendMerge(group.canonical, group.duplicateIds, group.preservedNoteKeys, group.addedExternalIds, result.dryRun))
    return [...blocks, ...(result.dryRun ? ["", "dry run: nothing changed. Re-run with --apply to merge."] : [])].join("\n")
  }
  if (command.kind === "friend.list") {
    const listAll = store.listAll
    if (!listAll) return "friend store does not support listing"
    const friends = await listAll.call(store)
    if (friends.length === 0) return "no friends found"

    const lines = friends.map((f) => {
      const trust = f.trustLevel ?? "unknown"
      return `${f.id}  ${f.name}  ${trust}`
    })
    return lines.join("\n")
  }

  if (command.kind === "friend.show") {
    const record = await store.get(command.friendId)
    if (!record) return `friend not found: ${command.friendId}`
    return JSON.stringify(record, null, 2)
  }

  if (command.kind === "friend.create") {
    const now = new Date().toISOString()
    const id = randomUUID()
    const trustLevel = (command.trustLevel ?? "acquaintance") as TrustLevel
    await store.put(id, {
      id,
      name: command.name,
      trustLevel,
      externalIds: [],
      tenantMemberships: [],
      toolPreferences: {},
      notes: {},
      totalTokens: 0,
      createdAt: now,
      updatedAt: now,
      schemaVersion: 1,
    })
    return `created: ${id} (${command.name}, ${trustLevel})`
  }

  if (command.kind === "friend.update") {
    if (!await store.get(command.friendId)) return `friend not found: ${command.friendId}`
    if (command.trustLevel) await (await import("@ouro.bot/friends")).setFriendTrust(store, command.friendId, command.trustLevel)
    const relationship = {
      ...(command.admissionState ? { admissionState: command.admissionState } : {}),
      ...(command.initiativePolicy ? { initiativePolicy: command.initiativePolicy } : {}),
      ...(command.capabilityProfileId ? { capabilityProfileId: command.capabilityProfileId } : {}),
    }
    if (Object.keys(relationship).length > 0) {
      const current = (await store.get(command.friendId))!
      await store.put(command.friendId, { ...current, ...relationship, updatedAt: new Date().toISOString() })
    }
    const changed = [
      command.trustLevel ? `trust=${command.trustLevel}` : "",
      command.admissionState ? `admission=${command.admissionState}` : "",
      command.initiativePolicy ? `initiative=${command.initiativePolicy}` : "",
      command.capabilityProfileId ? `profile=${command.capabilityProfileId}` : "",
    ].filter(Boolean).join(", ")
    return `updated: ${command.friendId} → ${changed}`
  }

  if (command.kind === "friend.link") {
    const { linkExternalId } = await import("@ouro.bot/friends")
    const result = await linkExternalId(store, command.friendId, {
      provider: command.provider,
      externalId: command.externalId,
    })
    if (result.status === "not_found") return `friend not found: ${command.friendId}`
    if (result.status === "noop") return `identity already linked: ${command.provider}:${command.externalId}`
    // Anything but linked or merged changed nothing (for example conflict_requires_operator or retry_unsupported).
    if (result.status !== "linked" && result.status !== "merged") {
      return `not linked: ${command.provider}:${command.externalId} (${[result.status, result.message].filter(Boolean).join(": ")})`
    }
    const mergeMessage = result.status === "merged" ? " (merged orphan)" : ""
    return `linked ${command.provider}:${command.externalId} to ${command.friendId}${mergeMessage}`
  }

  // command.kind === "friend.unlink"
  const { unlinkExternalId } = await import("@ouro.bot/friends")
  const result = await unlinkExternalId(store, command.friendId, {
    provider: command.provider,
    externalId: command.externalId,
  })
  if (result.status === "not_found") return `friend not found: ${command.friendId}`
  if (result.status === "noop") return `identity not linked: ${command.provider}:${command.externalId}`
  return `unlinked ${command.provider}:${command.externalId} from ${command.friendId}`
}

function renderFriendMerge(target: FriendRecord, retiredIds: string[], preservedNoteKeys: string[], addedExternalIds: ExternalId[], dryRun: boolean): string {
  const verb = dryRun ? "would merge" : "merged"
  const lines = [`${verb} ${retiredIds.length} record(s) into ${target.id} (${target.name}, ${target.trustLevel})`]
  for (const id of retiredIds) lines.push(`  ${dryRun ? "would retire" : "retired"} ${id}`)
  for (const externalId of addedExternalIds) lines.push(`  ${dryRun ? "would link" : "linked"} ${externalId.provider}:${externalId.externalId}${externalId.tenantId ? ` (tenant ${externalId.tenantId})` : ""}`)
  if (preservedNoteKeys.length > 0) lines.push(`  kept conflicting notes as: ${preservedNoteKeys.join(", ")}`)
  return lines.join("\n")
}

async function executeFriendLinkCode(command: Extract<FriendCliCommand, { kind: "friend.linkCode" }>, store: FriendStore, agentRoot: string): Promise<string> {
  let friend: FriendRecord | null
  if (command.friendId) {
    friend = await store.get(command.friendId)
    if (!friend || friend.id !== command.friendId) return `friend not found: ${command.friendId}`
  } else {
    // The person at this terminal owns the agent: their family record carries a local identity for this OS user.
    const { isLocalMachineOwnerIdentity, machineOwnerUsername } = await import("@ouro.bot/friends")
    const owner = machineOwnerUsername()
    const all = store.listAll ? await store.listAll() : []
    const candidates = all.filter((record) => record.trustLevel === "family"
      && record.externalIds.some((externalId) => isLocalMachineOwnerIdentity(externalId.provider, externalId.externalId, owner)))
    if (candidates.length === 0) return "error: no family record names this machine's owner. Pass --friend <friend-id>."
    if (candidates.length > 1) return `error: ${candidates.length} family records name this machine's owner. Run \`ouro friend dedupe --apply\` first, or pass --friend <friend-id>.`
    friend = candidates[0]!
  }
  const issued = issueLinkCode({
    agentRoot,
    friend,
    ...(command.channel ? { channel: command.channel } : {}),
    ...(command.ttlMinutes ? { ttlMs: command.ttlMinutes * 60 * 1000 } : {}),
    issuedBy: "cli",
  })
  const minutes = Math.round((Date.parse(issued.expiresAt) - Date.now()) / 60000)
  const where = issued.channel ? `from your ${issued.channel} account` : "from the account you want to link"
  return [
    `link code for ${friend.name} (${friend.trustLevel}): ${issued.code}`,
    `Send exactly this code to ${path.basename(agentRoot, ".ouro")} ${where}, in a 1:1 chat, within ${minutes} minutes. It works once.`,
  ].join("\n")
}

/** The card an ouro-v2 agent serves, asked of the agent, so what is handed out is what other agents get. */
async function a2aCardOnV2(command: Extract<A2ACliCommand, { kind: "a2a.card" }> & { agent: string }, deps: OuroCliDeps): Promise<string> {
  const { agent } = command
  const { a2aListen, liveA2ACard } = await import("./connect-v2")
  const setUp = `ouro connect a2a --agent ${shellArg(agent)}`
  if (command.baseUrl) {
    throw Object.assign(new Error(`--base-url works only for agents on v1. ${agent} runs on ouro-v2, whose card names the address it was set up with. To change that, run: ${setUp} --public-url ${command.baseUrl.startsWith("https://") ? shellArg(command.baseUrl) : "<https address that leads here>"}`), { code: "v1-only-flag" })
  }
  const listen = a2aListen(agent, deps)
  if (!listen) throw Object.assign(new Error(`${agent} doesn't take messages from other agents yet, so it has no card. Run: ${setUp}`), { code: "a2a-off" })
  const card = await liveA2ACard(agent, deps)
  if (!card) {
    throw Object.assign(new Error(`${agent} is set up to serve its card at ${listen}, and nothing there answers with it on this machine. Run: ouro doctor --agent ${shellArg(agent)}`), { code: "a2a-silent" })
  }
  const local = card.address !== undefined && ["localhost", "127.0.0.1", "[::1]"].includes(new URL(card.address).hostname)
  const text = command.json ? JSON.stringify(card.served, null, 2) : [
    ...(card.address ? [`card: ${card.address}`] : []),
    `did: ${card.did}`,
    card.address === undefined ? "It is reached through its relay, so other agents need the DID."
      : local ? `Only agents on this machine can open that card. For others, run: ${setUp} --public-url <https address that leads here>`
        : "Give the card's address to other agents.",
  ].join("\n")
  deps.writeStdout(text)
  return text
}

/** Changes, moves or copies an ouro-v2 agent's key with ouro-v2's own A2A program, which says in this terminal what to do next. */
async function a2aKeyOnV2(command: Extract<A2AClientCliCommand, { kind: "a2a.identity" }> & { agent: string }, deps: OuroCliDeps): Promise<string> {
  const { agent, keyAction, keyArgs = [] } = command
  if (command.json) throw Object.assign(new Error(`--change-key has no JSON answer for an agent on ouro-v2. Nothing was changed. Run it without --json.`), { code: "usage" })
  const root = agentBundleRoot(agent, deps)
  const { a2aKeySteps, knownDids } = await import("./a2a-key-v2")
  const { PUBLIC_A2A_IDENTITY_FILE } = await import("../../a2a/identity")
  const file = path.join(root, PUBLIC_A2A_IDENTITY_FILE)
  const known = knownDids(file)
  if (!known) {
    throw Object.assign(new Error(`${file} should name the DID other agents know ${agent} by, and can't be read. Nothing was changed. Restore it from the agent's Git history or a backup, then try again.`), { code: "a2a-identity-unreadable" })
  }
  /* v8 ignore next -- production default: tests name a home of their own @preserve */
  const home = deps.homeDir ?? os.homedir()
  const steps = a2aKeySteps({ known, root, home, agent, ...(keyAction ? { action: keyAction } : {}), keyArgs })
  if (!steps) throw a2aOff(agent)
  for (const step of steps) {
    /* v8 ignore next -- production default: tests stand in for the program @preserve */
    const exitCode = await (deps.runA2AProgram ?? runA2AProgram)(step)
    if (exitCode === null) throw v2Missing(`${agent} runs on ouro-v2`, "its A2A key can't be changed")
    if (exitCode !== 0) {
      deps.setExitCode?.(exitCode)
      if (step.some((word) => word === `--expect-did`)) deps.writeStdout("If it says it doesn't know --expect-did, the programs that run agents here are older than ouro. Run ouro update, then try again.")
      break
    }
  }
  return ""
}

function a2aOff(agent: string): Error {
  return Object.assign(new Error(`${agent} doesn't take messages from other agents yet, so it has no DID. Run: ouro connect a2a --agent ${shellArg(agent)}`), { code: "a2a-off" })
}

/** The DID an ouro-v2 agent publishes. Its key is ouro-v2's: looking for v1's would make a second one. */
async function a2aIdentityOnV2(command: Extract<A2AClientCliCommand, { kind: "a2a.identity" }> & { agent: string }, deps: OuroCliDeps): Promise<string> {
  const { agent } = command
  const root = agentBundleRoot(agent, deps)
  const { readPublishedA2ADid } = await import("../../a2a/identity")
  const did = readPublishedA2ADid(root)
  if (!did) throw a2aOff(agent)
  const text = command.json ? JSON.stringify({ did, agent }) : `did: ${did}`
  deps.writeStdout(text)
  return text
}

async function executeA2AClientCommand(command: A2AClientCliCommand, deps: OuroCliDeps): Promise<string> {
  if (command.kind === "a2a.identity" && command.agent && !command.copyForV2 && runsOnV2(command.agent, deps)) {
    const onV2 = { ...command, agent: command.agent }
    return command.changeKey || command.keyAction ? a2aKeyOnV2(onV2, deps) : a2aIdentityOnV2(onV2, deps)
  }
  if (command.kind === "a2a.identity" && (command.keyAction || command.keyArgs)) {
    throw Object.assign(new Error(`${command.agent} runs on v1, which keeps its A2A key in its vault. Nothing was changed. To give it a new key, run: ouro a2a identity --agent ${shellArg(command.agent!)} --change-key`), { code: "needs-v2" })
  }
  const { changeSelfA2AKey, copyA2AIdentityForV2, defaultA2AIdentityFile, loadOrMintA2AIdentityFile, loadSelfA2AIdentity } = await import("../../a2a/identity")
  if (command.kind === "a2a.identity" && command.agent && command.changeKey) {
    const changed = await changeSelfA2AKey({ agentName: command.agent })
    const next = `Restart the daemon to use the new key (\`ouro stop && ouro up\`): until then ${command.agent} still uses the old one. Agents that trust ${command.agent} follow it from its next message. Grants an operator tied to the old DID must be granted again. If a buddy agent keeps vault copies with ${command.agent}, seal them again: \`ouro vault escrow --agent <buddy>\`, then \`ouro vault escrow --agent ${command.agent}\`.`
    const message = command.json ? JSON.stringify({ agent: command.agent, ...changed, next }) : `old did: ${changed.oldDid}\nnew did: ${changed.newDid}\n${next}`
    deps.writeStdout(message)
    return message
  }
  if (command.kind === "a2a.identity" && command.agent) {
    const { did, ...self } = await loadSelfA2AIdentity({ agentName: command.agent })
    const copiedTo = command.copyForV2 ? await copyA2AIdentityForV2(command.agent, { did, ...self }) : undefined
    const message = command.json ? JSON.stringify({ did, agent: command.agent, keptIn: "agent vault", ...(copiedTo ? { copiedTo } : {}) })
      : [`did: ${did}`, `key: ${command.agent}'s vault`, ...(copiedTo ? [`copied for v2 to: ${copiedTo}`] : [])].join("\n")
    deps.writeStdout(message)
    return message
  }
  /* v8 ignore next -- the default file is under the real home dir; tests pass an explicit file @preserve */
  const identityFile = command.identityFile ?? defaultA2AIdentityFile()
  const identity = await loadOrMintA2AIdentityFile({ filePath: identityFile })
  // Replies are replay-checked against a durable ledger beside the identity file, so an old reply cannot be served again.
  const { openPrivateSeenLedger } = await import("../../a2a/seen-ledger")
  const replySeen = () => openPrivateSeenLedger(path.join(path.dirname(identityFile), "reply-ledger"))
  if (command.kind === "a2a.identity") {
    const message = command.json ? JSON.stringify({ did: identity.did, identityFile, keptIn: identity.keptIn }) : `did: ${identity.did}\nidentity file: ${identityFile}\nkey: ${identity.keptIn}`
    deps.writeStdout(message)
    return message
  }
  if (command.kind === "a2a.outbox") {
    const { callOutboxMethod } = await import("../../a2a/outbox-client")
    const call = command.action === "list" ? { method: "outbox/list" as const, params: { ...(command.since ? { since: command.since } : {}) } }
      : command.action === "ack" ? { method: "outbox/ack" as const, params: { ids: command.ids } }
        : await (async () => {
          // The resolution is signed with this machine's key: the Butler tells its owner "fixed" only for a holder's signature.
          const { signResolution } = await import("../../a2a/resolution-proof")
          const { ready } = await import("@ouro.bot/friends/a2a-client")
          const claim = { reportId: command.reportId!, version: command.version!, note: command.note!, resolvedAt: new Date().toISOString() }
          return { method: "report/resolve" as const, params: { id: claim.reportId, version: claim.version, note: claim.note, resolvedAt: claim.resolvedAt, proof: signResolution({ sodium: await ready(), identity, claim }) } }
        })()
    const result = await callOutboxMethod({
      cardUrl: command.to, ...call, identity, seen: replySeen(),
      /* v8 ignore next -- production CLI uses global fetch; tests inject fetch for a hermetic peer @preserve */
      ...(deps.fetchImpl ? { fetchImpl: deps.fetchImpl } : {}),
    })
    const message = command.json ? JSON.stringify(result) : JSON.stringify(result, null, 2)
    deps.writeStdout(message)
    return message
  }
  const { sendSealedA2AChat, A2ARpcError } = await import("../../a2a/client")
  let reply: Awaited<ReturnType<typeof sendSealedA2AChat>>
  try {
    reply = await sendSealedA2AChat({
      cardUrl: command.to,
      text: command.text,
      ...(command.conversationId ? { conversationId: command.conversationId } : {}),
      ...(command.delegated ? { onBehalfOf: "principal" as const } : {}),
      identity,
      seen: replySeen(),
      /* v8 ignore next -- production CLI uses global fetch; tests inject fetch for a hermetic peer @preserve */
      ...(deps.fetchImpl ? { fetchImpl: deps.fetchImpl } : {}),
    })
  } catch (error) {
    // A refused delegated command is an answer, not a crash: with --json the caller gets the reason and the next step.
    const data = error instanceof A2ARpcError ? (error.data as { reason?: unknown; nothingRan?: unknown; retry?: unknown; next?: unknown } | undefined) : undefined
    if (!command.json || typeof data?.reason !== "string") throw error
    return returnCliFailure(deps, JSON.stringify({
      ok: false, reason: data.reason, nothingRan: data.nothingRan, message: (error as Error).message, retry: data.retry, next: data.next,
    }))
  }
  const said = reply.replyLater ? "delivered (reply comes later)" : reply.text
  const message = command.json ? JSON.stringify(reply) : `${reply.peerName}: ${said}\n[conversation: ${reply.conversationId}]`
  deps.writeStdout(message)
  return message
}

/** Puts an ouro-v2 agent on a relay, or takes it off. The program reads the relay's invite from this terminal. */
async function a2aRelay(command: Extract<A2ACliCommand, { kind: "a2a.relay" }> & { agent: string }, deps: OuroCliDeps): Promise<string> {
  const { agent, join, keyArgs } = command
  if (!runsOnV2(agent, deps)) {
    throw Object.assign(new Error(`\`ouro a2a relay\` works for agents that run on ouro-v2, and ${agent} runs on v1, which uses no relay.`), { code: "needs-v2" })
  }
  const args = [...(join ? ["join-relay", join] : ["leave-relay"]), "--bundle", agentBundleRoot(agent, deps), ...keyArgs]
  /* v8 ignore next -- production default: tests stand in for the program @preserve */
  const exitCode = await (deps.runA2AProgram ?? runA2AProgram)(args)
  if (exitCode === null) throw v2Missing(`${agent} runs on ouro-v2`, "its relay can't be changed")
  if (exitCode !== 0) deps.setExitCode?.(exitCode)
  return ""
}

async function executeA2ACommand(command: A2ACliCommand & { agent: string }, deps: OuroCliDeps): Promise<string> {
  if (command.kind === "a2a.relay") return a2aRelay({ ...command, agent: command.agent }, deps)
  if (command.kind === "a2a.card") {
    if (runsOnV2(command.agent, deps)) return a2aCardOnV2(command, deps)
    const { buildA2AAgentCard } = await import("../../a2a/card")
    const { defaultA2APort } = await import("../../a2a/config")
    const { endpointForCard } = await import("../../a2a/client")
    const baseUrl = command.baseUrl ?? `http://127.0.0.1:${defaultA2APort(command.agent)}`
    const card = buildA2AAgentCard({ agentName: command.agent, baseUrl })
    /* v8 ignore next -- buildA2AAgentCard always emits a JSON-RPC endpoint @preserve */
    const endpoint = endpointForCard(card) ?? "unknown"
    const message = command.json
      ? JSON.stringify(card, null, 2)
      : [
          `A2A agent card for ${command.agent}`,
          `card URL: ${baseUrl.replace(/\/+$/, "")}/.well-known/agent-card.json`,
          `endpoint: ${endpoint}`,
          JSON.stringify(card, null, 2),
        ].join("\n")
    deps.writeStdout(message)
    return message
  }

  if (command.kind === "a2a.escalation" || command.kind === "a2a.delegatedCommands") {
    const { executeDelegatedCommandsCommand, executeEscalationCommand } = await import("../../a2a/trust-commands")
    const { friendRecordReader } = await import("../../a2a/friend-record-reader")
    /* v8 ignore next -- production default bundles root; tests inject bundlesRoot @preserve */
    const agentRoot = path.join(deps.bundlesRoot ?? getAgentBundlesRoot(), `${command.agent}.ouro`)
    const context = {
      agentName: command.agent,
      agentRoot,
      store: friendRecordReader(agentRoot),
      now: new Date(deps.now?.() ?? Date.now()),
      /* v8 ignore next -- production reads the real euid; tests inject isRoot @preserve */
      isRoot: deps.isRoot ? deps.isRoot() : process.geteuid?.() === 0,
      /* v8 ignore next -- production reads the stored identity; tests inject ownA2ADid @preserve */
      ownDid: async () => deps.ownA2ADid ? deps.ownA2ADid(command.agent) : (await import("../../a2a/identity")).readOwnA2ADid(command.agent),
      publishedDid: async () => (await import("../../a2a/identity")).readPublishedA2ADid(agentRoot),
    }
    const message = command.kind === "a2a.escalation" ? await executeEscalationCommand(command, context) : await executeDelegatedCommandsCommand(command, context)
    deps.writeStdout(message)
    return message
  }

  /* v8 ignore next -- false branch is foreground serve, intentionally ignored below because it waits for signals @preserve */
  if (command.kind === "a2a.onboard") {
    const onV2 = runsOnV2(command.agent, deps)
    const v2 = onV2 ? { v2: { agentRoot: agentBundleRoot(command.agent, deps), refusal: "a2a-peer-refused" } } : {}
    if (command.did) {
      const { onboardA2AClientByDid } = await import("../../a2a/onboarding")
      const { record, canAnswer } = await onboardA2AClientByDid({
        ...v2,
        agentName: command.agent,
        did: command.did,
        name: command.name!,
        ...(command.trustLevel ? { trustLevel: command.trustLevel } : {}),
        /* v8 ignore next -- production CLI falls back to the canonical bundle root; tests inject isolated roots @preserve */
        ...(deps.bundlesRoot ? { bundlesRoot: deps.bundlesRoot } : {}),
      })
      const message = [
        `onboarded A2A client: ${record.name}`,
        `friend id: ${record.id}`,
        /* v8 ignore next -- upsertAgentPeer always writes an explicit TrustLevel @preserve */
        `trust: ${record.trustLevel ?? "unknown"}`,
        `did: ${command.did}`,
        ...(canAnswer ? [] : [`${record.trustLevel === "stranger"
          ? `${command.agent} turns ${record.name}'s messages away while it is a stranger: run this again with --trust acquaintance, or more. After that ${command.agent} still`
          : `${record.name} can write to ${command.agent}, but ${command.agent}`} can't answer: no address is known for it. If it publishes a card, run ouro a2a onboard --agent ${command.agent} --card-url <its card>.`]),
        ...(onV2 ? [] : [`Next: ouro friend update ${record.id} --agent ${command.agent} --admission active --initiative reactive_only --profile <capability-profile-id>`]),
      ].join("\n")
      deps.writeStdout(message)
      return message
    }

    const { onboardA2APeer } = await import("../../a2a/onboarding")
    const record = await onboardA2APeer({
      ...v2,
      agentName: command.agent,
      cardUrl: command.cardUrl!,
      ...(command.trustLevel ? { trustLevel: command.trustLevel } : {}),
      ...(command.name ? { name: command.name } : {}),
      /* v8 ignore next -- production CLI falls back to the canonical bundle root; tests inject isolated roots @preserve */
      ...(deps.bundlesRoot ? { bundlesRoot: deps.bundlesRoot } : {}),
      /* v8 ignore next -- production CLI uses global fetch; tests inject fetch for hermetic cards @preserve */
      ...(deps.fetchImpl ? { fetchImpl: deps.fetchImpl } : {}),
    })
    const message = [
      `onboarded A2A peer: ${record.name}`,
      `friend id: ${record.id}`,
      /* v8 ignore next -- onboardA2APeer always writes an explicit TrustLevel @preserve */
      `trust: ${record.trustLevel ?? "unknown"}`,
      /* v8 ignore next -- onboardA2APeer validates and persists an A2A endpoint before returning @preserve */
      `endpoint: ${record.agentMeta?.a2a?.endpointUrl ?? "unknown"}`,
      ...(onV2 ? [`${command.agent} can write to ${record.name} and answer it. Next: have ${record.name} add ${command.agent} too, from the card that ouro connect a2a --agent ${command.agent} prints.`] : []),
    ].join("\n")
    deps.writeStdout(message)
    return message
  }

  /* v8 ignore start -- foreground serve intentionally waits for process signals; a2a/server has route-level coverage @preserve */
  const { startA2AServer } = await import("../../a2a/server")
  const { escalationOptionsFor, sendOwnerNoticeViaTelegram } = await import("../../a2a/escalation-wiring")
  const handle = await startA2AServer({
    agentName: command.agent,
    ...escalationOptionsFor(command.agent, (notice) => sendOwnerNoticeViaTelegram(command.agent, notice)),
    ...(command.host ? { host: command.host } : {}),
    ...(command.port ? { port: command.port } : {}),
    ...(command.baseUrl ? { baseUrl: command.baseUrl } : {}),
    ...(command.path ? { path: command.path } : {}),
  })
  const message = `A2A listening for ${command.agent}\nendpoint: ${handle.endpointUrl}\ncard: ${handle.url.replace(/\/+$/, "")}/.well-known/agent-card.json`
  deps.writeStdout(message)
  await new Promise<void>((resolve) => {
    process.once("SIGINT", () => resolve())
    process.once("SIGTERM", () => resolve())
  })
  await handle.close()
  return message
  /* v8 ignore stop */
}

// ── Dev mode helpers ──

/* v8 ignore start -- repo resolution for ouro dev: repoPath branch tested via daemon-cli-dev; clone requires real git/npm @preserve */
function getDevConfigPath(): string {
  return path.join(getOuroCliHome(), "dev-config.json")
}

function readPersistedDevPath(): string | null {
  try {
    const raw = fs.readFileSync(getDevConfigPath(), "utf-8")
    const config = JSON.parse(raw) as { repoPath?: string }
    if (typeof config.repoPath === "string") return config.repoPath
  } catch { /* no persisted path */ }
  return null
}

function persistDevPath(repoPath: string): void {
  const configPath = getDevConfigPath()
  fs.mkdirSync(path.dirname(configPath), { recursive: true })
  fs.writeFileSync(configPath, JSON.stringify({ repoPath }), "utf-8")
}

function resolveDevRepoCwd(
  command: Extract<OuroCliCommand, { kind: "daemon.dev" }>,
  checkExists: (p: string) => boolean,
  deps: OuroCliDeps,
): string {
  if (command.repoPath) {
    persistDevPath(command.repoPath)
    return command.repoPath
  }
  if (deps.getRepoCwd) return deps.getRepoCwd()
  const persisted = readPersistedDevPath()
  if (persisted && checkExists(path.join(persisted, ".git"))) {
    deps.writeStdout(`using persisted dev repo: ${persisted}`)
    return persisted
  }
  return getRepoRoot()
}

function resolveClonePath(
  options: { clonePath?: string },
  checkExists: (p: string) => boolean,
  deps: OuroCliDeps,
): string {
  const cloneTarget = options.clonePath ?? path.join(os.homedir(), "Projects", "ouroboros")
  if (checkExists(path.join(cloneTarget, ".git"))) {
    // Existing repo — pull latest and rebuild
    deps.writeStdout(`pulling latest in ${cloneTarget}...`)
    execSync("git pull", { cwd: cloneTarget, stdio: "inherit" })
    deps.writeStdout(`installing dependencies in ${cloneTarget}...`)
    execSync("npm install", { cwd: cloneTarget, stdio: "inherit" })
    persistDevPath(cloneTarget)
    return cloneTarget
  }

  // Fresh clone
  deps.writeStdout(`cloning ouroboros to ${cloneTarget}...`)
  const HARNESS_CANONICAL_REPO_URL = "https://github.com/ourostack/ouroboros.git"
  fs.mkdirSync(path.dirname(cloneTarget), { recursive: true })
  execSync(`git clone ${HARNESS_CANONICAL_REPO_URL} "${cloneTarget}"`, { stdio: "inherit" })
  deps.writeStdout(`installing dependencies in ${cloneTarget}...`)
  execSync("npm install", { cwd: cloneTarget, stdio: "inherit" })
  deps.writeStdout(`building in ${cloneTarget}...`)
  try {
    execSync("npm run build", { cwd: cloneTarget, stdio: "inherit" })
  } catch {
    throw new Error(`build failed in ${cloneTarget}. check the output above.`)
  }
  return cloneTarget
}
/* v8 ignore stop */

function hookSentinelGitStatus(): ContextLossSentinelGitStatus {
  return {
    ok: false,
    error: "skipped during session-start hook to keep lifecycle hook bounded; run `ouro work sentinel refresh --agent <agent>` for full bundle git status",
  }
}

async function refreshHookSentinel(command: HookCliCommand, deps: OuroCliDeps): Promise<void> {
  if (command.event !== "session-start") return
  const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
  const bundleRoot = path.join(bundlesRoot, `${command.agent}.ouro`)
  try {
    await refreshContextLossSentinel(command.agent, bundleRoot, {
      trigger: "session_start",
      gitStatus: hookSentinelGitStatus,
    })
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.hook_sentinel_refresh_error",
      message: "claude code hook Sentinel refresh failed",
      meta: {
        agent: command.agent,
        eventType: command.event,
        error: error instanceof Error ? error.message : String(error),
      },
    })
  }
}

// ── Main CLI execution ──

export async function runOuroCli(args: string[], deps: OuroCliDeps = createDefaultOuroCliDeps()): Promise<string> {
  if (args.length === 2 && args[1] === "--json" && (args[0] === "help" || args[0] === "--help" || args[0] === "-h")) {
    const text = cliHelpJson()
    deps.writeStdout(text)
    return text
  }

  if (args.length === 1 && (args[0] === "--help" || args[0] === "-h")) {
    const helpText = getGroupedHelp()
    const text = ttyBoardEnabled(deps)
      ? renderCommandBoard(deps, {
          title: "Help",
          subtitle: "Everything Ouro can do from the terminal.",
          summary: "Pick a command family here, then ask for details with `ouro help <command>`.",
          sections: [
            {
              title: "Command groups",
              lines: helpText.split("\n").filter(Boolean),
            },
          ],
        })
      : helpText
    deps.writeStdout(text)
    return text
  }

  if (args.length === 1 && (args[0] === "-v" || args[0] === "--version")) {
    const text = formatVersionOutput()
    deps.writeStdout(text)
    return text
  }

  let parsedCommand: OuroCliCommand
  try {
    parsedCommand = parseOuroCommand(args)
  } catch (parseError) {
    if (deps.startChat && deps.listDiscoveredAgents && args.length === 1) {
      const discovered = await Promise.resolve(deps.listDiscoveredAgents())
      if (discovered.includes(args[0])) {
        if (await openV2Chat(args[0], deps)) return ""
        await ensureDaemonRunning(deps)
        await deps.startChat(args[0])
        return ""
      }
    }
    // Every other error the parser throws is about the words it was given; the cards name it `usage`.
    const refusal = parseError as Error & { code?: string }
    refusal.code ??= "usage"
    throw refusal
  }

  const resolvedCommand = await resolveCommandAgent(parsedCommand, deps)
  if (!resolvedCommand.ok) {
    if (resolvedCommand.failureMode === "return-message") {
      if (resolvedCommand.code === "which-agent") deps.setExitCode?.(1)
      deps.writeStdout(resolvedCommand.message)
      return resolvedCommand.message
    }
    throw Object.assign(new Error(resolvedCommand.message), { code: resolvedCommand.code })
  }
  let command: ResolvedOuroCliCommand = resolvedCommand.command

  if (command.kind === "v2.run" || command.kind === "v2.read" || command.kind === "v2.keep") return handToV2(command, deps)
  refuseUnknownAgent(command, deps)
  refuseV1Only(command, deps)

  if ((command.kind === "mcp-serve" || command.kind === "acp-serve") && runsOnV2(command.agent, deps)) return serveFromV2(command, deps)

  if (command.kind === "hook") {
    // Settings from when the agent was on v1 still call this. ouro-v2 has no place for these notes but a model turn each.
    // Settings also outlive the agent they name.
    if (runsOnV2(command.agent, deps) || isUnknownAgent(command.agent, deps)) {
      const answer = JSON.stringify({ continue: true })
      deps.writeStdout(answer)
      return answer
    }
    await refreshHookSentinel(command, deps)
  }

  if (command.kind === "nerves-review") {
    return executeNervesReviewCommand(command, deps)
  }

  if (command.kind === "service.install" || command.kind === "service.uninstall") {
    if (!deps.linuxService) {
      const message = "ouro service is unavailable here (dep not wired)"
      deps.writeStdout(message)
      return message
    }
    if (command.kind === "service.uninstall") {
      const removed = await deps.linuxService.uninstall()
      const message = removed ? `removed the Ouro service at ${removed.path}` : "no Ouro service is installed"
      deps.writeStdout(message)
      return message
    }
    const installed = deps.linuxService.install({
      init: command.init,
      print: command.print,
      ...(command.path ? { path: command.path } : {}),
      ...(command.supervision ? { supervision: command.supervision } : {}),
    })
    const message = installed.written
      ? [
        `installed the Ouro ${command.init} service at ${installed.path}`,
        "`ouro up` now starts the daemon through it, and it restarts the daemon if it fails.",
        ...(command.init === "sysv" ? ["Your init system runs it at boot if it runs this path (BusyBox and Buildroot run /etc/init.d/S*)."] : []),
      ].join("\n")
      : installed.content
    deps.writeStdout(message)
    return message
  }

  if (command.kind === "git.status") {
    const { renderGitAvailability } = await import("./portable-git-install")
    const message = deps.describeGit ? renderGitAvailability(await deps.describeGit()) : "ouro git status is unavailable here (dep not wired)"
    deps.writeStdout(message)
    return message
  }

  if (command.kind === "git.install") {
    const message = await installPortableGitForCli(deps, command.force)
    deps.writeStdout(message.text)
    if (!message.ok) deps.setExitCode?.(1)
    return message.text
  }

  if (args.length === 0) {
    const discovered = await Promise.resolve(
      deps.listDiscoveredAgents ? deps.listDiscoveredAgents() : defaultListDiscoveredAgents(),
    )
    /* v8 ignore start -- the interactive home shell is exercised extensively in daemon-cli tests; V8 miscounts this orchestrator because it chains through recursive command handoffs and early chat health exits @preserve */
    if (interactiveHumanSurfaceEnabled(deps) && canAskPerson(deps)) {
      const onlyTryouts = discovered.length > 0 && discovered.every((agent) => hasNoModel(agentBundleRoot(agent, deps)))
      const homePrompt = renderOuroHomeScreen({
        agents: discovered,
        onlyTryouts,
        isTTY: true,
        columns: deps.stdoutColumns ?? process.stdout.columns,
      })
      const homeActions = buildOuroHomeActions(discovered, onlyTryouts)
      let homeAction = resolveOuroHomeAction(await deps.promptInput!(homePrompt), homeActions)
      while (!homeAction) {
        homeAction = resolveOuroHomeAction(await deps.promptInput!(`That isn't one of these. Type a number from 1 to ${homeActions.length}, or q to leave: `), homeActions)
      }
      if (homeAction.kind === "chat" && homeAction.agent) {
        if (await openV2Chat(homeAction.agent, deps)) return ""
        await ensureDaemonRunning(deps)
        const health = await checkProviderHealthBeforeChat(homeAction.agent, deps)
        if (!health.ok) return health.output
        if (deps.startChat) {
          await deps.startChat(homeAction.agent)
          return ""
        }
        command = { kind: "chat.connect", agent: homeAction.agent }
      /* v8 ignore start -- human home menu routing is exercised by dedicated CLI tests; V8 miscounts this chained dispatch block around recursive handoffs @preserve */
      } else if (homeAction.kind === "up") {
        return runOuroCli(["up"], deps)
      } else if (homeAction.kind === "connect") {
        const targetAgent = discovered.length === 1
          ? discovered[0]
          : await promptForNamedAgent("Connect an agent", "Choose who you want to onboard.", discovered, deps)
        return runOuroCli(["connect", "--agent", targetAgent], deps)
      /* v8 ignore start -- thin recursive handoff into the fully tested repair command suite @preserve */
      } else if (homeAction.kind === "repair") {
        const targetAgent = discovered.length === 1
          ? discovered[0]
          : await promptForNamedAgent("Repair an agent", "Choose who needs attention.", discovered, deps)
        return runOuroCli(["repair", "--agent", targetAgent], deps)
      /* v8 ignore stop */
      } else if (homeAction.kind === "help") {
        const text = getGroupedHelp()
        deps.writeStdout(text)
        return text
      /* v8 ignore stop */
      /* v8 ignore start -- home clone routing is covered by higher-level screen tests; V8 miscounts this prompt guard beside the ignored recursive handoff @preserve */
      } else if (homeAction.kind === "clone") {
        const remote = (await deps.promptInput!("Git remote URL for the agent bundle: ")).trim()
        if (!remote) {
          const message = "no remote URL provided — clone cancelled."
          deps.writeStdout(message)
          return message
        }
        /* v8 ignore next -- thin recursive handoff into the fully tested clone command suite @preserve */
        return runOuroCli(["clone", remote], deps)
      /* v8 ignore stop */
      } else if (homeAction.kind === "hatch") {
        if (deps.runSerpentGuide) {
          emitNervesEvent({
            component: "daemon",
            event: "daemon.first_run_choice_hatch",
            message: "user chose hatch in first-run flow",
            meta: {},
          })
          return hatchWithGuide(deps)
        }
        command = { kind: "hatch.start" }
      /* v8 ignore next -- empty home exit shortcut has no side effects beyond returning to the shell @preserve */
      } else if (homeAction.kind === "exit") {
        return ""
      }
    /* v8 ignore stop */
    } else if (discovered.length === 0 && deps.runSerpentGuide) {
      if (!canAskPerson(deps) && await hatchesOnV2(deps, false)) {
        throw needsTerminal(`There are no agents here yet, and no terminal to ask what to do about it. Bring one over with ${ouroCommand(deps)} clone <git remote>, or make a new one with ${hatchAnswersHelp(deps)}`)
      }
      // Hatch-or-clone choice when promptInput is available
      /* v8 ignore next -- dedicated first-run tests cover the prompt-present path; the no-prompt path falls through to the same hatch bootstrap below @preserve */
      if (deps.promptInput) {
        const choice = await deps.promptInput("No agents found. Would you like to hatch a new agent or clone an existing one? (hatch/clone): ")
        if (choice.trim().toLowerCase() === "clone") {
          emitNervesEvent({
            component: "daemon",
            event: "daemon.first_run_choice_clone",
            message: "user chose clone in first-run flow",
            meta: {},
          })
          /* v8 ignore next -- ?? fallback: promptInput always returns string in practice @preserve */
          const remote = (await deps.promptInput("Enter the git remote URL for the agent bundle: "))?.trim() ?? ""
          if (!remote) {
            deps.writeStdout("no remote URL provided — skipping clone")
            // Fall through to hatch flow
          } else {
            return await runOuroCli(["clone", remote], deps)
          }
        }
        emitNervesEvent({
          component: "daemon",
          event: "daemon.first_run_choice_hatch",
          message: "user chose hatch in first-run flow",
          meta: {},
        })
      }

      return hatchWithGuide(deps)
    } else if (discovered.length === 0) {
      command = { kind: "hatch.start" }
    } else if (discovered.length === 1) {
      if (deps.startChat) {
        if (await openV2Chat(discovered[0], deps)) return ""
        await ensureDaemonRunning(deps)
        const health = await checkProviderHealthBeforeChat(discovered[0], deps)
        if (!health.ok) return health.output
        await deps.startChat(discovered[0])
        return ""
      }
      command = { kind: "chat.connect", agent: discovered[0] }
    } else {
      if (deps.startChat && deps.promptInput && canAskPerson(deps)) {
        const prompt = `who do you want to talk to?\n${discovered.map((a, i) => `${i + 1}. ${a}`).join("\n")}\n`
        const answer = await deps.promptInput(prompt)
        const selected = discovered.includes(answer) ? answer : discovered[parseInt(answer, 10) - 1]
        if (!selected) throw new Error("Invalid selection")
        if (await openV2Chat(selected, deps)) return ""
        await ensureDaemonRunning(deps)
        const health = await checkProviderHealthBeforeChat(selected, deps)
        if (!health.ok) return health.output
        await deps.startChat(selected)
        return ""
      }
      const message = `who do you want to talk to? ${discovered.join(", ")} (use: ouro chat <agent>)`
      deps.setExitCode?.(1)
      deps.writeStdout(message)
      return message
    }
    emitNervesEvent({
      component: "daemon",
      event: "daemon.cli_auto_route",
      message: "routed bare ouro command from discovered agents",
      meta: { target: command.kind, count: discovered.length },
    })
  }
  emitNervesEvent({
    component: "daemon",
    event: "daemon.cli_command",
    message: "ouro CLI command invoked",
    meta: { kind: command.kind },
  })

  if (command.kind === "help") {
    const helpText = command.command
      ? (getCommandHelp(command.command) ?? `Unknown command: ${command.command}\n\n${getGroupedHelp()}`)
      : getGroupedHelp()
    const text = ttyBoardEnabled(deps)
      ? renderCommandBoard(deps, {
          title: "Help",
          subtitle: command.command ? `Reference for ${command.command}.` : "Everything Ouro can do from the terminal.",
          summary: command.command
            ? `A closer look at ${command.command}.`
            : "Pick a command family here, then ask for details with `ouro help <command>`.",
          sections: [
            {
              title: command.command ? "Command" : "Command groups",
              lines: helpText.split("\n").filter(Boolean),
            },
          ],
        })
      : helpText
    deps.writeStdout(text)
    return text
  }

  if (command.kind === "bluebubbles.replay") {
    const { replayBlueBubblesMessage, formatBlueBubblesReplayText } = await import("../../senses/bluebubbles/replay")
    const replay = await replayBlueBubblesMessage({
      agentName: command.agent,
      messageGuid: command.messageGuid,
      eventType: command.eventType,
    })
    const text = command.json
      ? JSON.stringify(replay, null, 2)
      : formatBlueBubblesReplayText(replay)
    deps.writeStdout(text)
    return text
  }

  if (command.kind === "bluebubbles.host") {
    if (command.action === "install" || command.action === "repair") {
      // Only an account some agent declares as its iMessage host may get a BlueBubbles server.
      const targetUsername = command.target?.username ?? currentOsAccount().username
      const hostCheck = checkBlueBubblesHostTarget(targetUsername, declaredBlueBubblesHosts(deps.bundlesRoot ?? getAgentBundlesRoot()))
      if (!hostCheck.ok) throw Object.assign(new Error(hostCheck.message), { code: "not-imessage-host" })
    }
    if (command.target) {
      installBlueBubblesHostSharedHelper({
        assetPath: path.resolve(__dirname, "../../../assets/bluebubbles-host"),
      })
      const handoff = requestCrossUserBlueBubblesHostAction({
        action: command.action,
        username: command.target.username,
        uid: command.target.uid,
        targetHomeDir: command.target.homeDir,
        originHomeDir: deps.homeDir ?? os.homedir(),
      })
      const text = command.json
        ? JSON.stringify(handoff, null, 2)
        : [
            `human-required: run in ${command.target.username}'s logged-in desktop Terminal: ${handoff.helperCommand}`,
            `collect: ${handoff.collectCommand}`,
          ].join("\n")
      deps.writeStdout(text)
      return text
    }
    const outcome = await runBlueBubblesHostAction(command.action, createDefaultBlueBubblesHostDeps())
    const text = command.json
      ? JSON.stringify(outcome, null, 2)
      : formatBlueBubblesHostActionText(outcome)
    deps.writeStdout(text)
    return text
  }

  if (command.kind === "bluebubbles.host.collect") {
    const collection = collectCrossUserBlueBubblesHostAction({
      requestId: command.requestId,
      originHomeDir: deps.homeDir ?? os.homedir(),
    })
    const text = command.json ? JSON.stringify(collection, null, 2) : collection.detail
    deps.writeStdout(text)
    return text
  }

  if (command.kind === "bluebubbles.context-smoke") {
    const { smokeBlueBubblesContext, formatBlueBubblesContextSmokeText } = await import("../../senses/bluebubbles/context-smoke")
    const smoke = await smokeBlueBubblesContext({
      agentName: command.agent,
      messageGuid: command.messageGuid,
      persist: command.persist,
    })
    const text = command.json
      ? JSON.stringify(smoke, null, 2)
      : formatBlueBubblesContextSmokeText(smoke)
    deps.writeStdout(text)
    return text
  }

  if (isRsvpCliCommand(command)) {
    const { runRsvpCliCommand } = await import("../../rsvp/cli")
    return runRsvpCliCommand(command, deps)
  }

  if (command.kind === "connect") {
    return executeConnect(command, deps)
  }

  if (command.kind === "account.ensure") {
    return executeAccountEnsure(command, deps)
  }


  if (command.kind === "mail.backfill-indexes") {
    return executeMailBackfillIndexes(command, deps)
  }

  if (command.kind === "mail.sweep-orphans") {
    const { runHostedRawSweep } = await import("../../mailroom/sweep-orphans-cli")
    const text = await runHostedRawSweep(command.agent, command.live === true)
    deps.writeStdout(text)
    return text
  }

  if (command.kind === "mail.sync-cache") {
    const { runHostedMailCacheSync } = await import("../../mailroom/cache-sync-cli")
    const text = await runHostedMailCacheSync(command.agent, deps.writeStdout)
    deps.writeStdout(text)
    return text
  }

  if (command.kind === "daemon.up") {
    // ── dev mode cleanup: delete dev-config.json so the wrapper stops dispatching to dev repo ──
    /* v8 ignore start -- dev-config cleanup: requires real filesystem state @preserve */
    try {
      const devConfigPath = getDevConfigPath()
      if (fs.existsSync(devConfigPath)) {
        fs.unlinkSync(devConfigPath)
      }
    } catch { /* best effort */ }
    /* v8 ignore stop */

    // ── dev mode delegation: ouro up from a dev repo delegates to installed binary ──
    // Only runs when detectMode is explicitly injected (via createDefaultOuroCliDeps or tests)
    if (deps.detectMode) {
      const runtimeMode = deps.detectMode()
      if (runtimeMode === "dev") {
        /* v8 ignore next -- defensive: getInstalledBinaryPath always injected in tests @preserve */
        const installedBinary = deps.getInstalledBinaryPath ? deps.getInstalledBinaryPath() : null
        if (installedBinary) {
          deps.writeStdout("delegating to installed ouro...")
          /* v8 ignore next 3 -- defensive: execInstalledBinary always injected; missing branch unreachable @preserve */
          if (deps.execInstalledBinary) {
            deps.execInstalledBinary(installedBinary, args)
          }
          /* v8 ignore next 2 -- unreachable after exec replaces process @preserve */
          return ""
        }
        const message = "no installed version found. run: npx ouro.bot@latest"
        deps.writeStdout(message)
        return message
      }
    }

    const linkedVersionBeforeUp = deps.getCurrentCliVersion?.() ?? null

    const outputIsTTY = deps.isTTY ?? process.stdout.isTTY === true
    const progress = new UpProgress({
      write: deps.writeRaw ?? deps.writeStdout,
      isTTY: outputIsTTY,
      columns: deps.stdoutColumns ?? process.stdout.columns,
      now: deps.now ?? (() => Date.now()),
      autoRender: true,
    })
    const daemonAliveAtBootStart = await deps.checkSocketAlive(deps.socketPath)
    if (!daemonAliveAtBootStart) {
      const homeFilesystemProblem = deps.checkHomeFilesystem?.() ?? null
      if (homeFilesystemProblem) {
        deps.writeStdout(homeFilesystemProblem)
        return homeFilesystemProblem
      }
    }
    ;(progress as { setPhasePlan?: (labels: readonly string[]) => void }).setPhasePlan?.(bootPhasePlan(daemonAliveAtBootStart))

    // ── versioned CLI update check ──
    const versionIntent = deps.readVersionIntent?.() ?? null
    const pinnedUpdate = versionIntent?.mode === "pinned" && !command.latest
    // The update lock keeps this `ouro up` from installing a release in the middle of a self-update pass, including
    // the pass's own `ouro up` restart of the daemon (2026-11-27: that restart installed a newer release and the pass
    // rolled back the healthy daemon running it).
    const releaseUpdateLock = deps.checkForCliUpdate && !pinnedUpdate && deps.acquireSelfUpdateLock
      ? deps.acquireSelfUpdateLock()
      : undefined
    if (deps.checkForCliUpdate && pinnedUpdate) {
      progress.startPhase("update check")
      progress.completePhase("update check", `pinned to ${versionIntent.targetVersion}`)
    } else if (deps.checkForCliUpdate && releaseUpdateLock === null) {
      progress.startPhase("update check")
      progress.completePhase("update check", "skipped: another update is running")
      emitNervesEvent({
        component: "daemon",
        event: "daemon.cli_update_check_skipped_for_update_in_progress",
        message: "left updating to the self-update pass or ouro up that holds the update lock",
        meta: {},
      })
    } else if (deps.checkForCliUpdate) {
      progress.startPhase("update check")
      progress.updateDetail(`current runtime: ${getPackageVersion()}\nchecking npm registry\ncontinuing startup if it stays quiet`)
      let pendingReExec = false
      let updateCheckStatus = "up to date"
      try {
        const { result: updateResult, timedOut } = await runCliUpdateCheckWithTimeout(
          deps.checkForCliUpdate,
          deps.updateCheckTimeoutMs ?? CLI_UPDATE_CHECK_TIMEOUT_MS,
        )
        const shouldAdoptLatestTarget = Boolean(
          updateResult.latestVersion && (updateResult.available || command.latest || !versionIntent),
        )
        if (shouldAdoptLatestTarget && updateResult.latestVersion) {
          /* v8 ignore next -- fallback: getCurrentCliVersion always injected in tests @preserve */
          const currentVersion = linkedVersionBeforeUp ?? "unknown"
          const targetVersion = updateResult.latestVersion
          // A reachable source can lag behind what is installed (a stale mirror
          // or a failed lookup), so startup only ever moves forward. Going back
          // is `ouro rollback`.
          const wouldDowngrade = linkedVersionBeforeUp !== null && compareCliVersions(targetVersion, linkedVersionBeforeUp) < 0
          const needsActivation = !wouldDowngrade && (updateResult.available || linkedVersionBeforeUp !== targetVersion)
          if (wouldDowngrade) {
            updateCheckStatus = updateResult.unanswered && updateResult.unanswered.length > 0
              ? `check incomplete (kept ${linkedVersionBeforeUp}; ${updateResult.unanswered.join(", ")} did not answer, and the newest release that did, ${targetVersion}, is older)`
              : `up to date (kept ${linkedVersionBeforeUp}; newest reachable release ${targetVersion} is older)`
            emitNervesEvent({
              level: "warn",
              component: "daemon",
              event: "daemon.cli_update_downgrade_refused",
              message: "refused to downgrade to an older published release",
              meta: { installedVersion: linkedVersionBeforeUp, publishedVersion: targetVersion, explicitLatest: Boolean(command.latest) },
            })
          }
          if (needsActivation) {
            try {
              await deps.installCliVersion!(targetVersion)
            } catch (installError) {
              const said = installError instanceof Error ? installError.message : String(installError)
              throw new Error(`could not install ${targetVersion}: ${said}`, { cause: installError })
            }
            const validation = deps.validateCliVersionForActivation?.(targetVersion)
            if (validation && !validation.ok) {
              throw new Error(`refusing to activate ${targetVersion}: ${validation.message}`)
            }
          }
          writeVersionIntentWithRecoveryLauncher(deps, { schemaVersion: 1, mode: "latest", targetVersion: wouldDowngrade ? linkedVersionBeforeUp : targetVersion })
          if (needsActivation) {
            deps.activateCliVersion!(targetVersion)
            progress.completePhase("update check", `installed ${targetVersion}`)
            const changelogCommand = buildChangelogCommand(currentVersion, targetVersion)
            /* v8 ignore next -- buildChangelogCommand is non-null when an actual newer version is installed @preserve */
            if (changelogCommand) {
              deps.writeStdout(`review changes with: ${changelogCommand}`)
            }
            pendingReExec = true
          }
        } else if (updateResult.error) {
          updateCheckStatus = summarizeCliUpdateCheckStatus(updateResult.error, timedOut)
        }
      /* v8 ignore start -- update check error: tested via daemon-cli-update-flow.test.ts @preserve */
      } catch (error) {
        updateCheckStatus = summarizeCliUpdateCheckStatus(error)
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.cli_update_check_error",
          message: "CLI update check failed",
          meta: { error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error) },
        })
      }
      /* v8 ignore stop */
      releaseUpdateLock?.()
      if (pendingReExec) {
        progress.end()
        deps.reExecFromNewVersion!(args)
      } else {
        progress.completePhase("update check", updateCheckStatus)
      }
    }

    progress.startPhase("system setup")
    // Global wrapper sync runs npm. It must not overlap an updater-controlled restart.
    await performSystemSetup(deps, releaseUpdateLock === null || versionIntent?.reason === "auto-rollback")
    progress.completePhase("system setup")

    // Track whether we've already printed the "ouro updated to" message
    // this turn so the bundle-meta-fallback path below doesn't double-print.
    // There are three independent paths that can detect "the binary just
    // got newer":
    //   1. checkForCliUpdate found a newer version on npm (above) — this
    //      path always re-execs, so the duplicate-detect runs in a
    //      different process and the in-process tracker doesn't apply.
    //   2. ensureCurrentVersionInstalled (called from performSystemSetup)
    //      flipped the CurrentVersion symlink because the running package
    //      version is newer than what the symlink pointed at. This is the
    //      common npx path.
    //   3. bundle-meta.json's stored runtime version differs from the
    //      running version (fallback for when path 2 couldn't activate
    //      but the binary is still newer).
    //
    // Verified live on 2026-04-08: npx download triggered both path 2 and
    // path 3 in the same process and the user saw the message printed twice.
    // Path 3's existing `linkedVersionBeforeUp !== currentVersion` guard
    // catches the cross-process re-exec case (path 1) but not the
    // in-process double-fire case (path 2 + path 3 in the same process).
    let printedUpdateMessage = false

    const linkedVersionAfterSetup = deps.getCurrentCliVersion?.() ?? null
    const runtimeVersion = getPackageVersion()
    if (linkedVersionBeforeUp && linkedVersionBeforeUp !== runtimeVersion && linkedVersionAfterSetup === runtimeVersion) {
      deps.writeStdout(`ouro updated to ${runtimeVersion} (was ${linkedVersionBeforeUp})`)
      const changelogCommand = buildChangelogCommand(linkedVersionBeforeUp, runtimeVersion)
      if (changelogCommand) {
        deps.writeStdout(`review changes with: ${changelogCommand}`)
      }
      printedUpdateMessage = true
    }

    const v2Start = await startV2Agents(command.agent, deps, progress)
    if (v2Start) {
      if (v2Start.leaveV1Alone) progress.end()
      deps.writeStdout(v2Start.text)
      if (v2Start.leaveV1Alone) return v2Start.text
    }

    // Run update hooks before starting daemon so user sees the output
    registerUpdateHook(bundleMetaHook)
    registerUpdateHook(agentConfigV2Hook)
    const bundlesRoot = getAgentBundlesRoot()
    const currentVersion = getPackageVersion()

    // Snapshot the previous CLI version from the first bundle-meta before
    // hooks overwrite it. This detects when npx downloaded a newer CLI.
    const previousCliVersion = readFirstBundleMetaVersion(bundlesRoot)

    const updateSummary = await applyPendingUpdates(bundlesRoot, currentVersion)

    // Notify about CLI binary update (npx downloaded a new version).
    // Skip when the symlink already points to the running version — that
    // means path 1 (checkForCliUpdate + reExecFromNewVersion) already
    // printed the update message before re-exec. Also skip when path 2
    // (the symlink-flip detector above) already printed in this same
    // process — otherwise npx invocations print the message twice.
    /* v8 ignore start -- CLI update detection: tested via daemon-cli-version-detect.test.ts @preserve */
    if (
      !printedUpdateMessage
      && previousCliVersion
      && previousCliVersion !== currentVersion
      && linkedVersionBeforeUp !== currentVersion
    ) {
      deps.writeStdout(`ouro updated to ${currentVersion} (was ${previousCliVersion})`)
      const changelogCommand = buildChangelogCommand(previousCliVersion, currentVersion)
      /* v8 ignore next -- buildChangelogCommand is non-null when previous/current runtime versions differ @preserve */
      if (changelogCommand) {
        deps.writeStdout(`review changes with: ${changelogCommand}`)
      }
    }
    /* v8 ignore stop */

    if (updateSummary.updated.length > 0) {
      const agents = updateSummary.updated.map((e) => e.agent)
      const from = updateSummary.updated[0].from
      const to = updateSummary.updated[0].to
      const fromStr = from ? ` (was ${from})` : ""
      const count = agents.length
      progress.startPhase("agent updates")
      progress.completePhase("agent updates", `${count} agent${count === 1 ? "" : "s"} to runtime ${to}${fromStr}`)
    }

    // ── stale bundle pruning ──
    const prunedBundles = pruneStaleEphemeralBundles({ bundlesRoot: deps.bundlesRoot })
    if (prunedBundles.length > 0) {
      progress.startPhase("bundle cleanup")
      progress.completePhase("bundle cleanup", `pruned ${prunedBundles.length} stale bundle${prunedBundles.length === 1 ? "" : "s"}`)
    }

    // ── manual-clone detection: offer to enable sync for manually cloned bundles ──
    await checkManualCloneBundles({
      bundlesRoot: deps.bundlesRoot ?? bundlesRoot,
      promptInput: deps.promptInput,
    })

    // ── Layer 2 sync probe: pre-flight `git pull` for every sync-enabled bundle ──
    // Runs BEFORE provider checks so that any agent.json changes pulled from
    // the remote are visible to the live-check that follows. The probe has a
    // hard 15s per-agent timeout via `runWithTimeouts`, so a hung remote
    // can't stall the boot. `--no-repair` doesn't change probe behavior — it
    // gates layer 3's RepairGuide invocation, which lands in a separate PR.
    //
    // Errors in the probe path itself are caught and logged — they must not
    // break the boot, since the probe is best-effort visibility, not a gate.
    // Layer 3: hoist sync-probe findings to outer scope so the
    // RepairGuide diagnostic call later in this function can include
    // them in its prompt. Default to [] when the probe was skipped or
    // threw — the runAgenticRepair callsite then sees "no sync
    // findings to report" rather than missing data.
    let bootSyncFindings: BootSyncProbeFinding[] = []
    progress.startPhase("sync probe")
    try {
      const syncProbeImpl = deps.runBootSyncProbeImpl ?? runBootSyncProbe
      const syncRows = listBundleSyncRows({ bundlesRoot: deps.bundlesRoot ?? bundlesRoot }).filter((row) => !runsOnV2(row.agent, deps))
      const syncProbeResult = await syncProbeImpl(syncRows, {
        bundlesRoot: deps.bundlesRoot ?? bundlesRoot,
      })
      bootSyncFindings = syncProbeResult.findings
      progress.completePhase("sync probe", summarizeSyncProbeFindings(syncProbeResult.findings))
      if (syncProbeResult.findings.length > 0) {
        writeSyncProbeSummary(deps, syncProbeResult.findings)
      }
      if (syncProbeResult.statuses && syncProbeResult.statuses.length > 0) {
        writeSyncProbeStatuses(deps, syncProbeResult.statuses)
      }
    } catch (probeError) {
      const message = probeError instanceof Error ? probeError.message : String(probeError)
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.boot_sync_probe_failed",
        message: "boot sync probe failed; continuing boot",
        meta: { error: message },
      })
      progress.completePhase("sync probe", "skipped (probe error)")
    }

    const daemonAliveBeforeStart = await deps.checkSocketAlive(deps.socketPath)
    ;(progress as { setPhasePlan?: (labels: readonly string[]) => void }).setPhasePlan?.(bootPhasePlan(daemonAliveBeforeStart))

    progress.startPhase("starting daemon")
    const daemonResult = await ensureDaemonRunning({
      ...deps,
      reportDaemonStartupPhase: (label) => {
        ;(progress as { announceStep?: (line: string) => void }).announceStep?.(label)
      },
    }, { initialAlive: daemonAliveBeforeStart, acceptRuntimeReplacementHandoff: true })
    if (!daemonResult.ok) {
      ;(progress as { failPhase?: (label: string, detail?: string) => void }).failPhase?.(
        "starting daemon",
        summarizeDaemonStartupFailure(daemonResult),
      )
      progress.end()
      return returnCliFailure(deps, daemonResult.message)
    }
    if (daemonResult.handedOff) {
      // A detached helper is replacing the daemon this command runs under, so
      // the checks below would talk to a daemon that is about to stop.
      progress.completePhase("starting daemon", "handed to a detached helper")
      progress.end()
      deps.writeStdout(daemonResult.message)
      return daemonResult.message
    }
    progress.completePhase("starting daemon", daemonProgressSummary(daemonResult))
    if (deps.ensureDaemonBootPersistence) {
      try {
        await Promise.resolve(deps.ensureDaemonBootPersistence(deps.socketPath))
      } catch (error) {
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.system_setup_launchd_error",
          message: "failed to persist daemon boot startup",
          meta: { error: error instanceof Error ? error.message : String(error), socketPath: deps.socketPath },
        })
      }
    }
    progress.startPhase("provider checks")
    const providerCheck = await checkAlreadyRunningAgentProviders(deps, (msg) => progress.updateDetail(msg))
    const providerDegraded = providerCheck.degraded
    daemonResult.stability = mergeStartupStability(daemonResult.stability, providerDegraded)
    progress.completePhase("provider checks", startupProviderCheckSummary(providerCheck))
    progress.startPhase("final daemon check")
    const finalDaemonCheck = await verifyDaemonReadyForHandoff(deps, {
      allowDegradedHealth: Boolean(
        command.noRepair
        && ((daemonResult.stability?.degraded.length ?? 0) > 0 || providerDegraded.length > 0),
      ),
      settleTimeoutMs: deps.finalDaemonHealthSettleTimeoutMs ?? FINAL_DAEMON_HEALTH_SETTLE_TIMEOUT_MS,
      settlePollIntervalMs: deps.finalDaemonHealthSettlePollIntervalMs ?? FINAL_DAEMON_HEALTH_SETTLE_POLL_INTERVAL_MS,
      onSettling: (reason) => progress.updateDetail(`${reason}\nwaiting for enabled senses to prove healthy`),
    })
    if (!finalDaemonCheck.ok) {
      ;(progress as { failPhase?: (label: string, detail?: string) => void }).failPhase?.(
        "final daemon check",
        finalDaemonCheck.summary,
      )
      progress.end()
      const message = finalDaemonCheck.message ?? "background service stopped before boot finished"
      // A distinct exit code lets the self-updater tell a health refusal from up itself failing.
      return returnCliFailure(deps, message, finalDaemonCheck.healthRefusal ? HANDOFF_HEALTH_REFUSED_EXIT_CODE : 1)
    }
    progress.completePhase("final daemon check", finalDaemonCheck.summary)
    progress.end()

    // Interactive repair for degraded agents (Unit 5) — skipped by --no-repair (Unit 6)
    if (daemonResult.stability?.degraded && daemonResult.stability.degraded.length > 0) {
      if (command.noRepair) {
        // --no-repair: write degraded summary and skip interactive repair
        writeProviderRepairSummary(deps, "Provider checks need attention", daemonResult.stability.degraded)
        deps.setExitCode?.(1)
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.no_repair_degraded_summary",
          message: "degraded agents detected with --no-repair, skipping interactive repair",
          meta: {
            degradedCount: daemonResult.stability.degraded.length,
          },
        })
      } else {
        const typedDegraded = daemonResult.stability.degraded.filter((entry) => isKnownReadinessIssue(entry.issue))
        const untypedDegraded = daemonResult.stability.degraded.filter((entry) => !isKnownReadinessIssue(entry.issue))
        let repairsAttempted = false
        let remainingDegraded: DegradedAgent[] = []

        if (typedDegraded.length > 0) {
          const guidedRepair = await runReadinessRepairForDegraded(typedDegraded, deps)
          if (guidedRepair.repairsAttempted) {
            repairsAttempted = true
          }
          remainingDegraded = mergeRemainingDegraded(remainingDegraded, guidedRepair.remainingDegraded)
        }

        // Layer 3: extended activation contract — fires when there are
        // untyped degraded entries OR when typed entries stack to ≥3 (compound
        // situations that warrant a RepairGuide-driven proposal pass). The
        // `--no-repair` flag short-circuits the entire decision via
        // `shouldFireRepairGuide`. The set passed into `runAgenticRepair` is
        // the union of typed + untyped so the diagnostic prompt has the full
        // picture. When the gate fires solely on typed-stacking,
        // `runAgenticRepair` is told via `forceDiagnosis: true` to bypass the
        // early-return that normally defers typed-only sets to the
        // deterministic typed repair flow that already ran above.
        const repairGuideShouldFire = shouldFireRepairGuide({
          untypedDegraded,
          typedDegraded,
          noRepair: Boolean(command.noRepair),
        })
        if (repairGuideShouldFire) {
          const repairInput = [...untypedDegraded, ...typedDegraded]
          const forceDiagnosis = untypedDegraded.length === 0 && typedDegraded.length >= 3
          const repairResult = await runAgenticRepair(repairInput, {
            /* v8 ignore start -- production provider discovery wiring @preserve */
            discoverWorkingProvider: async (agentName: string) => {
              const { discoverWorkingProvider: discover } = await import("./provider-discovery")
              const { pingProvider } = await import("../provider-ping")
              return discover({
                agentName,
                pingProvider: pingProvider as unknown as (provider: AgentProvider, config: Record<string, string>) => Promise<import("../provider-ping").PingResult>,
              })
            },
            createProviderRuntime: createAgenticDiagnosisProviderRuntime,
            readDaemonLogsTail: () => {
              try {
                const fs = require("node:fs") as typeof import("node:fs")
                const path = require("node:path") as typeof import("node:path")
                const logsDir = path.join(process.env["HOME"] ?? "", ".agentstate", "daemon", "logs")
                const files = fs.readdirSync(logsDir).filter((f: string) => f.endsWith(".log")).sort()
                if (files.length === 0) return "(no daemon logs found)"
                const lastLog = fs.readFileSync(path.join(logsDir, files[files.length - 1]!), "utf8")
                const lines = lastLog.split("\n")
                return lines.slice(-50).join("\n")
              } catch {
                return "(unable to read daemon logs)"
              }
            },
            /* v8 ignore stop */
            runInteractiveRepair,
            promptInput: deps.promptInput ?? (async () => "n"),
            writeStdout: deps.writeStdout,
            runAuthFlow: async (agent: string, providerOverride?: AgentProvider) => {
              await executeAuthRun({
                kind: "auth.run",
                agent,
                ...(providerOverride ? { provider: providerOverride } : {}),
              }, deps)
            },
            runVaultUnlock: async (agent: string) => {
              await executeVaultUnlock({ kind: "vault.unlock", agent }, deps)
            },
            skipQueueSummary: true,
            isTTY: deps.isTTY ?? process.stdout.isTTY === true,
            stdoutColumns: deps.stdoutColumns ?? process.stdout.columns,
            forceDiagnosis,
            syncFindings: bootSyncFindings,
          })
          if (repairResult.repairsAttempted) {
            repairsAttempted = true
            const repairedUntypedAgents = untypedDegraded
              .filter(hasRunnableInteractiveRepair)
              .map((entry) => entry.agent)
            const recheckedUntyped = repairedUntypedAgents.length > 0
              ? await checkAgentProviders(deps, repairedUntypedAgents, (msg) => progress.updateDetail(msg))
              : []
            const untouchedUntyped = untypedDegraded.filter((entry) => !repairedUntypedAgents.includes(entry.agent))
            remainingDegraded = mergeRemainingDegraded([...remainingDegraded, ...untouchedUntyped], recheckedUntyped)
          } else {
            remainingDegraded = mergeRemainingDegraded(remainingDegraded, untypedDegraded)
          }
        }

        if (repairsAttempted) {
          progress.startPhase("post-repair check")
          progress.completePhase("post-repair check", providerRepairCountSummary(remainingDegraded.length))
          if (remainingDegraded.length === 0) {
            deps.writeStdout("All set. Provider checks recovered after repair.")
          } else {
            writeProviderRepairSummary(deps, "Still needs attention", remainingDegraded)
            deps.writeStdout("Run `ouro up` again after these are fixed.")
          }
        } else if (untypedDegraded.length > 0) {
          writeProviderRepairSummary(deps, "Provider checks need attention", remainingDegraded)
        }
      }
    }

    return daemonResult.message
  }

  if (command.kind === "daemon.dev") {
    /* v8 ignore next -- defensive: existsSync always injected in tests @preserve */
    const checkExists = deps.existsSync ?? fs.existsSync

    /* v8 ignore next -- repo resolution dispatched to v8-ignored helper @preserve */
    let repoCwd = resolveDevRepoCwd(command, checkExists, deps)

    let entryPath = path.join(repoCwd, "dist", "heart", "daemon", "daemon-entry.js")
    if (!checkExists(entryPath) || !checkExists(path.join(repoCwd, ".git"))) {
      if (command.repoPath) {
        // Explicit --repo-path didn't have a valid repo — error
        const message = `no harness repo found at ${repoCwd}. run npm run build first.`
        deps.writeStdout(message)
        return message
      }
      /* v8 ignore start -- auto-clone: interactive prompt + existing repo discovery + real git/npm @preserve */
      const defaultClonePath = path.join(os.homedir(), "Projects", "ouroboros")
      if (checkExists(path.join(defaultClonePath, ".git"))) {
        deps.writeStdout(`found existing repo at ${defaultClonePath}`)
        try {
          repoCwd = resolveClonePath({ clonePath: defaultClonePath }, checkExists, deps)
          entryPath = path.join(repoCwd, "dist", "heart", "daemon", "daemon-entry.js")
        } catch (err) {
          const message = err instanceof Error ? err.message : String(err)
          deps.writeStdout(message)
          return message
        }
      } else if (deps.promptInput) {
        deps.writeStdout("no harness repo found.")
        const answer = await deps.promptInput(`already have a checkout? enter its path, or press enter to clone to ${defaultClonePath}: `)
        const cloneTarget = answer.trim() || defaultClonePath
        try {
          repoCwd = resolveClonePath({ clonePath: cloneTarget }, checkExists, deps)
          entryPath = path.join(repoCwd, "dist", "heart", "daemon", "daemon-entry.js")
        } catch (err) {
          const message = err instanceof Error ? err.message : String(err)
          deps.writeStdout(message)
          return message
        }
      } else {
        const message = `no harness repo found. run: ouro dev --repo-path /path/to/ouroboros`
        deps.writeStdout(message)
        return message
      }
      /* v8 ignore stop */
    }

    // Auto-build: always rebuild in dev mode so dist/ matches source
    /* v8 ignore start -- dev auto-build: execSync in repo cwd, tested manually @preserve */
    deps.writeStdout(`building from ${repoCwd}...`)
    try {
      execSync("npm run build", { cwd: repoCwd, stdio: "inherit" })
      entryPath = path.join(repoCwd, "dist", "heart", "daemon", "daemon-entry.js")
    } catch {
      const message = `build failed in ${repoCwd}. fix compilation errors and retry.`
      deps.writeStdout(message)
      return message
    }
    /* v8 ignore stop */

    /* v8 ignore start -- defensive: ensureDaemonBootPersistence always injected in tests @preserve */
    if (deps.ensureDaemonBootPersistence) {
      try {
        await Promise.resolve(deps.ensureDaemonBootPersistence(deps.socketPath))
      /* v8 ignore next -- defensive: boot persistence error should not block dev mode @preserve */
      } catch (error) {
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.dev_boot_persistence_error",
          message: "failed to persist daemon boot startup in dev mode",
          meta: { error: error instanceof Error ? error.message : String(error), socketPath: deps.socketPath },
        })
      }
      /* v8 ignore stop */
    }

    // Disable launchd KeepAlive before killing — prevents the installed daemon from respawning
    /* v8 ignore start -- dev launchd disable: requires real launchctl + plist on disk @preserve */
    const launchdDevDeps: Pick<LaunchdDeps, "exec" | "existsFile" | "removeFile" | "homeDir" | "userUid" | "job"> = {
      exec: (cmd: string) => { execSync(cmd) },
      existsFile: (p: string) => fs.existsSync(p),
      removeFile: (p: string) => { try { fs.unlinkSync(p) } catch { /* best effort */ } },
      homeDir: os.homedir(),
      userUid: process.getuid?.() ?? 0,
      job: hostDaemonJobView(os.homedir(), process.getuid?.() ?? 0),
    }
    if (isDaemonInstalled(launchdDevDeps) && uninstallLaunchAgent(launchdDevDeps)) {
      deps.writeStdout("disabled launchd auto-restart for dev mode")
    }
    /* v8 ignore stop */

    // Always force-restart in dev mode — you rebuilt, you want this code running
    /* v8 ignore start -- dev force-restart: socket alive/stop/spawn tested via integration; tests inject mocks @preserve */
    const alive = await deps.checkSocketAlive(deps.socketPath)
    if (alive) {
      try { await deps.sendCommand(deps.socketPath, { kind: "daemon.stop" }) } catch { /* already stopping */ }
    }
    deps.cleanupStaleSocket(deps.socketPath)
    const devEntry = path.join(repoCwd, "dist", "heart", "daemon", "daemon-entry.js")
    const startDevDaemon = deps.startDaemonProcess === (await import("./cli-defaults")).defaultStartDaemonProcess
      ? async (sp: string) => {
          const child = spawn("node", [devEntry, "--socket", sp], { detached: true, stdio: "ignore", env: { ...process.env, OURO_TURN: undefined } })
          child.unref()
          return { pid: child.pid ?? null }
        }
      : deps.startDaemonProcess
    /* v8 ignore stop */
    const started = await startDevDaemon(deps.socketPath)
    /* v8 ignore next -- defensive: pid is null only when spawn fails silently @preserve */
    const message = `daemon running in dev mode from ${repoCwd} (pid ${started.pid ?? "unknown"})\nrun 'ouro up' to return to production mode`
    deps.writeStdout(message)
    return message
  }

  if (command.kind === "rollback") return (await import("./versions-here")).rollBack(command, deps)

  if (command.kind === "version") return (await import("./versions-here")).showVersions(deps)

  // ── a2a client commands (this machine talks to an agent as a verified friend; no agent, no daemon) ──
  if (command.kind === "a2a.identity" || command.kind === "a2a.message" || command.kind === "a2a.outbox") {
    return executeA2AClientCommand(command, deps)
  }

  if (command.kind === "update") return (await import("./update-everything")).updateEverything(command, deps)

  // ── self-update (unattended-safe update pass; never starts a stopped daemon) ──
  if (command.kind === "self-update") {
    return executeSelfUpdate(command, deps)
  }

  if (command.kind === "self-update.enable" || command.kind === "self-update.disable" || command.kind === "self-update.status") {
    return executeHostSelfUpdate(command, deps)
  }

  if (command.kind === "external.event.repair" && agentsOnV2OnlyMachine(deps.bundlesRoot ?? getAgentBundlesRoot()).length > 0) {
    throw Object.assign(new Error("No agent on this machine is run by v1's daemon, whose event receipts this repairs. ouro-v2 keeps none, so there is nothing to repair. Doctor says what is wrong and how to fix it. Run: ouro doctor"), { code: "runs-on-v2" })
  }

  if (command.kind === "daemon.logs" && agentsOnV2OnlyMachine(deps.bundlesRoot ?? getAgentBundlesRoot()).length > 0) {
    throw Object.assign(new Error("No agent on this machine is run by v1's daemon, and ouro-v2 writes no daemon log. Doctor says what is wrong and how to fix it. Run: ouro doctor"), { code: "runs-on-v2" })
  }

  if (command.kind === "daemon.logs" && deps.tailLogs) {
    deps.tailLogs()
    return ""
  }

  if (command.kind === "daemon.logs.prune") {
    if (!deps.pruneDaemonLogs) {
      const message = "logs prune unavailable (dep not wired)"
      deps.writeStdout(message)
      return message
    }
    const result = deps.pruneDaemonLogs({
      agentName: command.agent,
      bundlesRoot: deps.bundlesRoot ?? getAgentBundlesRoot(),
    })
    const message = `compacted ${result.filesCompacted} file${result.filesCompacted === 1 ? "" : "s"}, freed ${result.bytesFreed} bytes`
    deps.writeStdout(message)
    return message
  }

  // ── hook: handle Claude Code lifecycle hooks ──
  /* v8 ignore start -- hook handler: reads real stdin, sends to real daemon @preserve */
  if (command.kind === "hook") {
    let stdinData = ""
    try {
      stdinData = require("fs").readFileSync(0, "utf-8")
    } catch { /* no stdin */ }

    let event: Record<string, unknown> = {}
    try { event = JSON.parse(stdinData) } catch { /* malformed */ }

    const eventType = command.event
    const sessionId = (event.session_id as string) ?? "unknown"
    const cwd = (event.cwd as string) ?? ""

    // Build notification content based on event type
    let content: string
    if (eventType === "session-start") {
      const model = (event.model as string) ?? ""
      const source = (event.source as string) ?? ""
      content = `[Claude Code session started: ${sessionId}, cwd: ${cwd}${model ? `, model: ${model}` : ""}${source ? `, source: ${source}` : ""}]`
    } else if (eventType === "stop") {
      const lastMsg = (event.last_assistant_message as string) ?? ""
      content = `[Claude Code session ended: ${sessionId}${lastMsg ? `, last: ${lastMsg.slice(0, 200)}` : ""}]`
    } else if (eventType === "post-tool-use") {
      const toolName = (event.tool_name as string) ?? ""
      content = `[Claude Code used ${toolName} in session ${sessionId}]`
    } else {
      content = `[Claude Code hook: ${eventType} in session ${sessionId}]`
    }

    // Send to the specific agent configured for this hook. Short-circuit
    // when the daemon socket file doesn't exist — otherwise every
    // Claude Code lifecycle event during a daemon-down window logs two
    // ENOENT errors in ouro.ndjson (one for message.send, one for
    // private.wake) which makes it hard to read the log around outages.
    // The hook is best-effort: dropping notifications when the daemon
    // is down is the correct behavior; we just don't want to log spam
    // about it.
    if (require("fs").existsSync(deps.socketPath)) {
      try {
        await deps.sendCommand(deps.socketPath, { kind: "message.send", from: `claude-code:${sessionId}`, to: command.agent, content } as DaemonCommand).catch(() => {})
        // Only wake the agent on session lifecycle boundaries, not on every
        // single tool use. A long Claude Code working session can fire
        // dozens of post-tool-use hooks per minute; waking the agent
        // synchronously on each one creates a feedback storm where the
        // private runtime is re-prompted faster than it can rest, the
        // "...time passing. anything stirring?" probe fires back-to-back,
        // and the agent burns its attention budget responding to wakes
        // instead of doing actual work. The message is still delivered
        // either way (above); the agent picks it up on its next natural
        // turn.
        if (eventType === "session-start" || eventType === "stop") {
          await deps.sendCommand(deps.socketPath, {
            kind: "private.wake",
            agent: command.agent,
            reason: `Claude Code ${eventType} hook`,
            triggerSource: "dev-tool-hook",
            budgetClass: "interactive",
            idempotencyKey: `dev-tool-hook:${command.agent}:${eventType}:${sessionId}`,
            originRefs: [
              { kind: "dev-tool-hook", id: eventType },
              { kind: "session", id: sessionId },
            ],
          } as DaemonCommand).catch(() => {})
        }
      } catch { /* daemon not running — silent */ }
    } else {
      emitNervesEvent({
        component: "daemon",
        event: "daemon.hook_skipped_no_socket",
        message: "claude code hook skipped — daemon socket missing",
        meta: { socketPath: deps.socketPath, eventType, agent: command.agent },
      })
    }

    // Output for Claude Code hook system
    deps.writeStdout(JSON.stringify({ continue: true }))
    return JSON.stringify({ continue: true })
  }
  /* v8 ignore stop */

  // ── setup: configure dev tool integration ──
  if (command.kind === "setup") {
    const { tool, agent: setupAgent } = command
    const platform = detectPlatform()

    // Windows native is not yet supported
    if (platform === "windows-native") {
      emitNervesEvent({
        component: "daemon",
        event: "daemon.setup_windows_native_unsupported",
        message: "Windows native setup not yet supported",
        meta: { tool, agent: setupAgent },
      })
      const message = "Windows native is not yet supported. Please run from WSL2: https://learn.microsoft.com/en-us/windows/wsl/install"
      deps.writeStdout(message)
      return message
    }

    // Resolve platform-specific paths and commands
    let claudeCmd: string
    let mcpServePrefix: string
    let hookPrefix: string
    let claudeConfigDir: string

    if (platform === "wsl") {
      const winProfile = execFileSync("cmd.exe", ["/C", "echo", "%USERPROFILE%"], { stdio: "pipe" }).toString().trim()
      const windowsHome = execFileSync("wslpath", ["-u", winProfile], { stdio: "pipe" }).toString().trim()
      emitNervesEvent({
        component: "daemon",
        event: "daemon.setup_wsl_home_resolved",
        message: "resolved Windows home from WSL",
        meta: { windowsHome },
      })
      claudeCmd = "claude.exe"
      mcpServePrefix = "wsl "
      hookPrefix = "wsl "
      claudeConfigDir = path.join(windowsHome, ".claude")
    } else {
      // macos or linux
      claudeCmd = "claude"
      mcpServePrefix = ""
      hookPrefix = ""
      claudeConfigDir = path.join(os.homedir(), ".claude")
    }

    const sourceRoot = getRepoRoot()
    const runtimeMode = detectRuntimeMode(sourceRoot)
    const baseMcpServeCommand = `ouro mcp-serve --agent ${setupAgent}`
    const mcpServeCommand = `${mcpServePrefix}${baseMcpServeCommand}`

    if (tool === "claude-code") {
      // 1. Register MCP server with Claude Code
      const mcpAddCmd = `${claudeCmd} mcp add ouro-${setupAgent} -s user -- ${mcpServeCommand}`
      const mcpRemoveCmd = `${claudeCmd} mcp remove -s user ouro-${setupAgent}`
      const otherName = otherClaudeServerName(`${claudeConfigDir}.json`, setupAgent)
      const mcpRegistration = otherName ? `already registered as ${otherName}, left as it is` : registerMcpServer(mcpAddCmd, mcpRemoveCmd)

      // 2. Write hooks config. An ouro-v2 agent takes no notes from them.
      const hooks = !runsOnV2(setupAgent, deps)
      fs.mkdirSync(claudeConfigDir, { recursive: true })
      if (hooks) {
        const settingsPath = path.join(claudeConfigDir, "settings.json")
        let settings: Record<string, unknown> = {}
        if (fs.existsSync(settingsPath)) {
          try {
            settings = JSON.parse(fs.readFileSync(settingsPath, "utf-8"))
          } catch { /* start fresh */ }
        }

        settings.hooks = {
          ...(settings.hooks as Record<string, unknown> ?? {}),
          SessionStart: [{ hooks: [{ type: "command", command: `${hookPrefix}ouro hook session-start --agent ${setupAgent}`, timeout: 5 }] }],
          Stop: [{ hooks: [{ type: "command", command: `${hookPrefix}ouro hook stop --agent ${setupAgent}`, timeout: 5 }] }],
          PostToolUse: [{ matcher: "Bash|Edit|Write", hooks: [{ type: "command", command: `${hookPrefix}ouro hook post-tool-use --agent ${setupAgent}`, timeout: 5 }] }],
        }

        fs.writeFileSync(settingsPath, JSON.stringify(settings, null, 2))
      }

      emitNervesEvent({
        component: "daemon",
        event: "daemon.setup_complete",
        message: "dev tool setup complete",
        meta: { tool, agent: setupAgent, runtimeMode, platform, mcpRegistration },
      })

      // 3. Write conversation formatting instructions
      const claudeMdPath = path.join(claudeConfigDir, "CLAUDE.md")
      const agentInstructions = `\n## Agent conversations (ouro)\nWhen using MCP \`send_message\`, \`ask\`, or another conversation tool to talk to an ouro agent, format the exchange clearly:\n- Before the tool call, briefly say what you're asking/telling the agent\n- After the response, quote the agent's reply in a blockquote, then add your reaction\n- Example: **Me → Agent:** "question" / > **Agent:** "response" / Your synthesis here\n`
      let existingClaudeMd = ""
      if (fs.existsSync(claudeMdPath)) {
        existingClaudeMd = fs.readFileSync(claudeMdPath, "utf-8")
      }
      if (!existingClaudeMd.includes("Agent conversations (ouro)")) {
        fs.writeFileSync(claudeMdPath, existingClaudeMd + agentInstructions)
      }

      const message = `setup complete: claude-code + ${setupAgent}\n  MCP server ${mcpRegistration}\n  ${hooks ? "hooks configured" : `no hooks added: ${setupAgent} runs on ouro-v2, which doesn't use them`}\n  conversation formatting instructions added\n${setupReloadNotice("claude-code")}`
      deps.writeStdout(message)
      return message
    } else {
      // tool === "codex" (parseSetupCommand validates tool, so this is the only remaining option)
      const mcpAddCmd = `codex mcp add ouro-${setupAgent} -- ${mcpServeCommand}`
      const mcpRemoveCmd = `codex mcp remove ouro-${setupAgent}`
      const mcpRegistration = registerMcpServer(mcpAddCmd, mcpRemoveCmd)
      const canary = await runMcpStatusCanary({
        agent: setupAgent,
        socketPath: deps.socketPath,
        command: process.execPath,
        commandArgs: mcpServeArgs(setupAgent, deps.socketPath, deps),
        timeoutMs: SETUP_CANARY_TIMEOUT_MS,
      })
      if (!canary.ok) deps.setExitCode?.(1)

      emitNervesEvent({
        component: "daemon",
        event: "daemon.setup_complete",
        message: "dev tool setup complete",
        meta: { tool, agent: setupAgent, runtimeMode, platform, mcpRegistration, canary: canary.classification },
      })

      const canarySummary = canary.ok
        ? canary.summary
        : `registration succeeded; bridge health failed — ${canary.summary}`
      const message = `setup complete: codex + ${setupAgent}\n  MCP registration: ${mcpRegistration}\n  MCP server ${mcpRegistration}\n  MCP canary: ${canary.classification}\n  ${canarySummary}\n${setupReloadNotice("codex")}`
      deps.writeStdout(message)
      return message
    }
  }

  if (command.kind === "mcp.canary") {
    const canarySocketPath = command.socketOverride ?? deps.socketPath
    const result = await runMcpStatusCanary({
      agent: command.agent,
      socketPath: canarySocketPath,
      command: process.execPath,
      commandArgs: mcpServeArgs(command.agent, canarySocketPath, deps),
      requiredSenses: command.requiredSenses ?? [],
    })
    if (!result.ok) deps.setExitCode?.(1)
    const message = command.json ? JSON.stringify(result, null, 2) : formatMcpStatusCanaryResult(result)
    deps.writeStdout(message)
    return message
  }

  if (command.kind === "mcp.doctor") {
    const canarySocketPath = command.socketOverride ?? deps.socketPath
    const result = await runMcpStatusCanary({
      agent: command.agent,
      socketPath: canarySocketPath,
      command: process.execPath,
      ignoreOverviewHealth: true,
      ignoreSenseHealth: true,
      hostStallObserved: command.hostStallObserved === true,
      commandArgs: mcpServeArgs(command.agent, canarySocketPath, deps),
    })
    if (!result.ok) deps.setExitCode?.(1)
    const jsonPayload = result.ok || result.repair
      ? { ...result, repair: result.repair ?? buildMcpBridgeRepairGuidance(command.agent) }
      : { ...result, nextSteps: buildMcpDoctorNextSteps(result, command.agent, runsOnV2(command.agent, deps)) }
    const message = command.json
      ? JSON.stringify(jsonPayload, null, 2)
      : formatMcpStatusDoctorResult(result, command.agent, runsOnV2(command.agent, deps))
    deps.writeStdout(message)
    return message
  }

  // ── mcp-serve: start MCP server in-process on stdin/stdout ──
  if (command.kind === "mcp-serve") {
    const createMcpServer = deps.createMcpServer ?? (await import("../mcp/mcp-server")).createMcpServer
    const friendId = command.friendId ?? `local-${os.userInfo().username}`
    const mcpSocketPath = (command as { socketOverride?: string }).socketOverride ?? deps.socketPath
    const mcpInput = deps.mcpServeInput ?? process.stdin
    const mcpOutput = deps.mcpServeOutput ?? process.stdout
    // Resolve the optional --workbench-mcp flag into a concrete runtime MCP
    // override. A string is taken as the explicit binary path (falling back to
    // discovery if it does not exist); a boolean opt-in (true) self-discovers
    // the installed OuroWorkbenchMCP. The resolved override is forwarded by the
    // bridge on every senseTurn and merged per-turn in the daemon — nothing is
    // written to agent.json.
    const workbenchMcpFlag = (command as { workbenchMcp?: string | true }).workbenchMcp
    const runtimeMcp = resolveWorkbenchRuntimeMcp(
      workbenchMcpFlag,
      deps,
      deps.workbenchMcpEnvironment ?? process.env,
    )
    if (workbenchMcpFlag !== undefined && !runtimeMcp) {
      throw new Error("Workbench MCP runtime coordinates are unavailable")
    }
    const server = createMcpServer({
      agent: command.agent,
      friendId,
      socketPath: mcpSocketPath,
      stdin: mcpInput,
      stdout: mcpOutput,
      ...(runtimeMcp ? { runtimeMcp } : {}),
    })
    emitNervesEvent({
      component: "daemon",
      event: "daemon.mcp_serve_started",
      message: "MCP server started via CLI",
      meta: { agent: command.agent, friendId, workbenchRuntimeMcp: !!runtimeMcp },
    })
    await runMcpServeCliLifecycle(server, mcpInput)
    return ""
  }

  if (command.kind === "shepherd.status" || command.kind === "shepherd.inspect" || command.kind === "shepherd.pause"
    || command.kind === "shepherd.resume" || command.kind === "shepherd.mandate.grant" || command.kind === "shepherd.mandate.revoke"
    || command.kind === "shepherd.reconcile" || command.kind === "shepherd.maintenance") {
    if (!deps.runShepherdOperation) throw new Error("Shepherd local administration service is unavailable")
    const text = JSON.stringify(await deps.runShepherdOperation(command), null, 2)
    deps.writeStdout(text)
    return text
  }

  if (command.kind === "shepherd.chat") {
    const daemonResult = deps.ensureDaemonForFrontend
      ? await deps.ensureDaemonForFrontend(command.agent)
      : await ensureDaemonRunning({
        ...deps,
        startDaemonProcess: (socketPath) => deps.startDaemonForFrontend
          ? deps.startDaemonForFrontend(socketPath, command.agent)
          : deps.startDaemonProcess(socketPath),
        reportDaemonStartupPhase: () => {},
      })
    if (!daemonResult.ok) throw new Error(daemonResult.message)
    const { frontendSocketPathForDaemon } = await import("../frontend-socket")
    const socketPath = frontendSocketPathForDaemon(deps.socketPath)
    if (deps.startShepherdChat) {
      await deps.startShepherdChat({ agent: command.agent, ...(command.session ? { session: command.session } : {}), ...(command.web ? { web: true } : {}), socketPath })
    } else if (command.web) {
      const { runShepherdAttention } = await import("../../senses/shepherd/attention")
      await runShepherdAttention({ agent: command.agent, ...(command.session ? { session: command.session } : {}), socketPath })
    } else {
      const { runShepherdComposer } = await import("../../senses/shepherd/composer")
      await runShepherdComposer({ agent: command.agent, ...(command.session ? { session: command.session } : {}), socketPath })
    }
    return ""
  }

  if (command.kind === "acp-serve") {
    // Dropped quietly, the client would get more or less than was asked for.
    const v2Flag = command.trust ? "--trust" : command.lane ? "--lane" : undefined
    if (v2Flag) {
      throw Object.assign(new Error(`${v2Flag} works only for agents on ouro-v2, and ${command.agent} runs on v1. Without it, run: ouro acp-serve --agent ${shellArg(command.agent)}`), { code: "v2-only-flag" })
    }
    const createAcpServer = deps.createAcpServer ?? (await import("../../senses/acp-server")).createAcpServer
    const resolveFriendId = deps.resolveFrontendFriendId ?? resolveFrontendFriendId
    const friendId = await resolveFriendId({
      agent: command.agent,
      ...(command.friendId ? { explicitFriendId: command.friendId } : {}),
      ...(deps.bundlesRoot ? { bundlesRoot: deps.bundlesRoot } : {}),
    })
    const commandSocketPath = command.socketOverride ?? deps.socketPath
    const { frontendSocketPathForDaemon } = await import("../frontend-socket")
    const input = deps.acpServeInput ?? process.stdin
    const output = deps.acpServeOutput ?? process.stdout
    const runtimeMcpServers = command.observeOnly
      ? undefined
      : resolveWorkbenchRuntimeMcp(
        command.workbenchMcp,
        deps,
        deps.workbenchMcpEnvironment ?? process.env,
      )
    if (!command.observeOnly && command.workbenchMcp !== undefined && !runtimeMcpServers) {
      throw new Error("Workbench MCP runtime coordinates are unavailable")
    }
    const daemonResult = deps.ensureDaemonForFrontend
      ? await deps.ensureDaemonForFrontend(command.agent)
      : await ensureDaemonRunning({
        ...deps,
        startDaemonProcess: (socketPath) => deps.startDaemonForFrontend
          ? deps.startDaemonForFrontend(socketPath, command.agent)
          : deps.startDaemonProcess(socketPath),
        reportDaemonStartupPhase: () => {},
      })
    if (!daemonResult.ok) {
      throw new Error(daemonResult.message)
    }
    const server = createAcpServer({
      agent: command.agent,
      friendId,
      frontendSocketPath: frontendSocketPathForDaemon(commandSocketPath),
      stdin: input,
      stdout: output,
      ...(command.observeOnly ? { disableTools: true } : {}),
      ...(runtimeMcpServers ? { runtimeMcpServers } : {}),
    })
    emitNervesEvent({
      component: "daemon",
      event: "daemon.acp_serve_started",
      message: "ACP frontend server started via CLI",
      meta: {
        agent: command.agent,
        friendId,
        observeOnly: command.observeOnly === true,
        workbenchRuntimeMcp: !!runtimeMcpServers,
      },
    })
    await runMcpServeCliLifecycle(server, input)
    return ""
  }

  if (command.kind === "private.decisions") {
    let response: DaemonResponse
    try {
      response = await deps.sendCommand(deps.socketPath, {
        kind: "private.decisions",
        agent: command.agent,
        limit: command.limit,
      } as DaemonCommand)
    } catch {
      daemonDown(command, deps)
    }
    if (!response.ok) {
      const message = response.error ?? "unknown error"
      deps.writeStdout(message)
      return message
    }
    const payload = privateDecisionReadPayloadFromDaemonData(response.data, command.agent)
    const message = command.json
      ? formatPrivateDecisionReadJson(payload)
      : formatPrivateDecisionReadText(payload)
    deps.writeStdout(message)
    return message
  }

  // ── mcp subcommands and desk for an agent on ouro-v2 ──
  if (command.kind === "mcp.list" || command.kind === "mcp.call" || command.kind === "desk") {
    // Orca takes no environment for an agent it launches, so a coding session there finds its turn by its pane.
    if (process.env.OURO_TURN === undefined && command.kind !== "mcp.list") {
      const turn = (await import("../../repertoire/coding/orca-turn")).orcaPaneTurn(deps.bundlesRoot ?? getAgentBundlesRoot())
      if (turn !== undefined) process.env.OURO_TURN = turn
    }
    const agent = await v2AgentForMcp(command, deps)
    if (agent) return mcpFromV2(agent, command, deps)
  }

  // ── mcp subcommands (routed through daemon socket) ──
  if (command.kind === "mcp.list" || command.kind === "mcp.call") {
    const daemonCommand = toDaemonCommand(command)
    let response: DaemonResponse
    try {
      response = await deps.sendCommand(deps.socketPath, daemonCommand)
    } catch {
      daemonDown(command, deps)
    }
    if (!response.ok) {
      const message = response.error ?? "unknown error"
      deps.writeStdout(message)
      return message
    }
    const message = formatMcpResponse(command, response)
    deps.writeStdout(message)
    return message
  }

  // ── desk umbrella (routed through daemon socket as mcp.call to "desk" server) ──
  if (command.kind === "desk") {
    return executeDeskCommand(command, deps, () => daemonDown(command, deps))
  }

  // ── Hosted Desk admin (HTTPS to the gateway after an Ouro sign-in; no daemon needed) ──
  if (command.kind === "desk.admin") {
    return executeDeskAdminCommand(command, deps)
  }

  // ── presence: one agent on several machines (local, no daemon needed) ──
  if (command.kind === "presence.join" || command.kind === "presence.handoff" || command.kind === "presence.status" || command.kind === "presence.failover" || command.kind === "presence.location") {
    return executePresence(command, deps)
  }

  // ── move: make this machine the agent's home (local, no daemon needed) ──
  if (command.kind === "agent.move") {
    return executeAgentMove(command, deps)
  }

  // ── migrate-to-desk (local, no daemon needed) ──
  if (command.kind === "migrate-to-desk") {
    /* v8 ignore start -- production default: uses real bundles root @preserve */
    const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
    /* v8 ignore stop */
    const { runMigrateToDesk } = await import("./migrate-to-desk")
    const result = await runMigrateToDesk({
      agent: command.agent,
      ...(command.root ? { root: command.root } : {}),
      bundlesRoot,
      ...(command.force ? { force: true } : {}),
      ...(command.dryRun ? { dryRun: true } : {}),
    })
    deps.writeStdout(result.summary)
    if (result.abortedExisting) deps.setExitCode?.(1)
    return result.summary
  }

  // ── habit subcommands (local, no daemon socket needed) ──
  if (command.kind === "habit.list" || command.kind === "habit.create" || command.kind === "habit.runs" || command.kind === "habit.inspect" || command.kind === "habit.summary" || command.kind === "habit.cancel") {
    const { createDegradedHabitFile, parseHabitFile, renderHabitFile } = await import("../habits/habit-parser")
    const { publishNewHabitDefinition } = await import("../habits/habit-lifecycle")
    const { applyHabitRuntimeState } = await import("../habits/habit-runtime-state")
    const { listHabitRunReceipts, readHabitRunReceipt } = await import("../../arc/flight-recorder")
    const { readHabitSessionSummary } = await import("../habits/habit-session-summary")
    /* v8 ignore start -- production default: uses real bundle root @preserve */
    const bundleRoot = deps.agentBundleRoot ?? path.join(
      deps.bundlesRoot ?? getAgentBundlesRoot(),
      `${command.agent}.ouro`,
    )
    /* v8 ignore stop */
    const habitsDir = path.join(bundleRoot, "habits")

    if (command.kind === "habit.cancel") {
      const { cancelHabit } = await import("../habits/habit-cancel")
      const receipt = await cancelHabit({
        agentRoot: bundleRoot,
        habitId: command.habitName,
        evidenceLocator: command.evidenceLocator,
        authority: { kind: "offline_bridge" },
      }, deps.habitCancelDeps)
      deps.writeStdout(receipt.acknowledgement)
      return receipt.acknowledgement
    }

    if (command.kind === "habit.list") {
      let files: string[]
      try {
        files = fs.readdirSync(habitsDir).filter((f) => f.endsWith(".md") && f !== "README.md").sort()
      } catch {
        const message = "no habits found"
        deps.writeStdout(message)
        return message
      }
      if (files.length === 0) {
        const message = "no habits found"
        deps.writeStdout(message)
        return message
      }
      const lines: string[] = []
      for (const file of files) {
        const filePath = path.join(habitsDir, file)
        let habit
        try {
          const fileContent = fs.readFileSync(filePath, "utf-8")
          habit = applyHabitRuntimeState(bundleRoot, parseHabitFile(fileContent, filePath))
        } catch (error) {
          habit = createDegradedHabitFile(
            filePath,
            "read_error",
            "",
            error instanceof Error ? error.message : String(error),
          )
        }
        const lastRunStr = habit.lastRun ?? "never"
        const degradedReason = habit.status === "degraded" ? `  degradedReason=${habit.degradedReason}` : ""
        lines.push(`${habit.name}  cadence=${habit.cadence ?? "none"}  status=${habit.status}${degradedReason}  lastRun=${lastRunStr}`)
      }
      const message = lines.join("\n")
      deps.writeStdout(message)
      return message
    }

    if (command.kind === "habit.runs") {
      const receipts = listHabitRunReceipts(bundleRoot, { limit: command.limit })
      const message = receipts.length === 0
        ? "no habit runs found"
        : receipts.map((receipt) => [
          receipt.runId,
          `habit=${receipt.habitName}`,
          `trigger=${receipt.trigger}`,
          `outcome=${receipt.outcome}`,
          `endedAt=${receipt.endedAt}`,
          `receipt=${receipt.receiptLocator}`,
        ].join("  ")).join("\n")
      deps.writeStdout(message)
      emitNervesEvent({
        component: "daemon",
        event: "daemon.habit_runs_cli_read",
        message: "habit run receipts listed from CLI",
        meta: { agent: command.agent, limit: command.limit, count: receipts.length },
      })
      return message
    }

    if (command.kind === "habit.inspect") {
      const receipt = readHabitRunReceipt(bundleRoot, command.runId)
      if (!receipt) {
        const message = `error: habit run '${command.runId}' not found`
        deps.writeStdout(message)
        deps.setExitCode?.(1)
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.habit_run_cli_read_missing",
          message: "habit run receipt not found from CLI",
          meta: { agent: command.agent, runId: command.runId },
        })
        return message
      }
      const message = `${JSON.stringify(receipt, null, 2)}\n`
      deps.writeStdout(message)
      emitNervesEvent({
        component: "daemon",
        event: "daemon.habit_run_cli_read",
        message: "habit run receipt read from CLI",
        meta: { agent: command.agent, runId: command.runId },
      })
      return message
    }

    if (command.kind === "habit.summary") {
      const summary = readHabitSessionSummary(bundleRoot, {
        ...(command.runId ? { runId: command.runId } : {}),
        ...(command.habitName ? { habitName: command.habitName } : {}),
        ...(command.operationId ? { operationId: command.operationId } : {}),
        ...(command.which ? { which: command.which } : {}),
      })
      if (!summary) {
        const message = "error: habit summary not found"
        deps.writeStdout(message)
        deps.setExitCode?.(1)
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.habit_summary_cli_read_missing",
          message: "habit run summary not found from CLI",
          meta: { agent: command.agent, runId: command.runId, habitName: command.habitName, operationId: command.operationId, which: command.which },
        })
        return message
      }
      const message = command.json ? `${JSON.stringify(summary, null, 2)}\n` : renderHabitSummaryCli(summary)
      deps.writeStdout(message)
      emitNervesEvent({
        component: "daemon",
        event: "daemon.habit_summary_cli_read",
        message: "habit run summary read from CLI",
        meta: { agent: command.agent, runId: summary.runId, habitName: summary.habitName, json: command.json },
      })
      return message
    }

    // habit.create
    const filePath = path.join(habitsDir, `${command.name}.md`)
    const now = new Date().toISOString()
    const habitContent = renderHabitFile(
      {
        title: command.name,
        cadence: command.cadence ?? "null",
        status: "active",
        created: now,
      },
      `Habit: ${command.name}`,
    )
    const publication = publishNewHabitDefinition({
      agentRoot: bundleRoot,
      habitId: command.name,
      bytes: habitContent,
    })
    if (publication === "exists") {
      const message = `error: habit '${command.name}' already exists`
      deps.writeStdout(message)
      return message
    }
    const message = `created: ${filePath}`
    deps.writeStdout(message)
    return message
  }

  // ── friend subcommands (local, no daemon socket needed) ──
  if (command.kind === "friend.list" || command.kind === "friend.show" || command.kind === "friend.create" ||
      command.kind === "friend.update" || command.kind === "friend.link" || command.kind === "friend.unlink" ||
      command.kind === "friend.linkCode" || command.kind === "friend.merge" || command.kind === "friend.dedupe") {
    // Derive agent-scoped friends dir from --agent flag or link/unlink's agent field
    const agentName = ("agent" in command && command.agent) ? command.agent : undefined
    const bundlesRoot = deps.bundlesRoot ?? /* v8 ignore next -- production default @preserve */ getAgentBundlesRoot()
    const forV2 = agentName && runsOnV2(agentName, deps) ? friendLineForV2(command) : null
    if (agentName && forV2) return runOnV2(agentName, forV2.slice(0, 2).join(" "), forV2.slice(2), "its friends can't be read or changed", deps)
    const agentRoot = agentName ? path.join(bundlesRoot, `${agentName}.ouro`) : bundlesRoot
    const friendsDir = path.join(agentRoot, "friends")
    /* v8 ignore next -- production default: requires full identity setup @preserve */
    const store = deps.friendStore ?? new (await import("@ouro.bot/friends")).FileFriendStore(friendsDir)
    const message = await executeFriendCommand(command, store, { agentRoot, friendsDir })
    deps.writeStdout(message)
    return message
  }

  if (command.kind === "a2a.card" || command.kind === "a2a.onboard" || command.kind === "a2a.serve" || command.kind === "a2a.escalation" || command.kind === "a2a.delegatedCommands" || command.kind === "a2a.relay") {
    return executeA2ACommand(command, deps)
  }

  if (command.kind === "gateway.serve") {
    const { runCreditGatewayCommand } = await import("../../gateway/server")
    return runCreditGatewayCommand(command, {
      writeStdout: deps.writeStdout,
      ...(deps.waitForShutdownSignal ? { waitForStop: deps.waitForShutdownSignal } : {}),
    })
  }

  // ── provider commands (local, no daemon socket needed) ──
  if (command.kind === "provider.use") {
    return executeProviderUse(command, deps)
  }

  if (command.kind === "provider.check") {
    if (runsOnV2(command.agent, deps)) return testOnV2(command.agent, command, deps)
    return executeProviderCheck(command, deps)
  }

  if (command.kind === "provider.status") {
    const v2Text = await v2AgentStatus(command.agent, command.json === true, deps)
    if (v2Text !== null) return v2Text
    if (command.json) throw new Error("ouro status --agent takes --json only for an agent that runs on ouro-v2. For this one: ouro status --agent <name>, or ouro status --json")
    return executeProviderStatus(command, deps)
  }

  if (command.kind === "provider.refresh") {
    return executeProviderRefresh(command, deps)
  }

  if (command.kind === "repair") {
    return executeRepair(command, deps)
  }

  if (command.kind === "vault.unlock") {
    return executeVaultUnlock(command, deps)
  }

  if (command.kind === "vault.create") {
    return executeVaultCreate(command, deps)
  }

  if (command.kind === "vault.replace") {
    return executeVaultReplace(command, deps)
  }

  if (command.kind === "vault.recover") {
    return executeVaultRecover(command, deps)
  }

  if (command.kind === "vault.status") {
    return executeVaultStatus(command, deps)
  }

  if (command.kind === "vault.config.set") {
    return executeVaultConfigSet(command, deps)
  }

  if (command.kind === "vault.config.status") {
    return executeVaultConfigStatus(command, deps)
  }

  if (command.kind === "vault.item.set") {
    return executeVaultItemSet(command, deps)
  }

  if (command.kind === "vault.copies-key") {
    return executeVaultCopiesKey(command, deps)
  }

  if (command.kind === "vault.escrow") {
    return executeVaultEscrow(command, deps)
  }

  if (command.kind === "vault.share") {
    return executeVaultShare(command, deps)
  }

  if (command.kind === "vault.shared-login") {
    return executeVaultSharedLogin(command, deps)
  }

  if (command.kind === "vault.provider-credential") {
    return executeVaultProviderCredential(command, deps)
  }

  if (command.kind === "vault.a2a-key") {
    return executeVaultA2AKey(command, deps)
  }

  if (command.kind === "vault.item.status") {
    return executeVaultItemStatus(command, deps)
  }

  if (command.kind === "vault.item.get") {
    return executeVaultItemGet(command, deps)
  }

  if (command.kind === "vault.item.list") {
    return executeVaultItemList(command, deps)
  }

  if (command.kind === "dns.workflow") {
    return executeDnsWorkflow(command, deps)
  }

  // ── plugin commands (local, no daemon socket needed) ──
  if (command.kind === "plugin.install") {
    return executePluginInstall(command, { writeStdout: deps.writeStdout })
  }
  if (command.kind === "plugin.list") {
    return executePluginList(command, { writeStdout: deps.writeStdout })
  }
  if (command.kind === "plugin.remove") {
    return executePluginRemove(command, { writeStdout: deps.writeStdout })
  }

  // ── auth (local, no daemon socket needed) ──
  if (command.kind === "auth.run") {
    return executeAuthRun(command, deps)
  }

  if (command.kind === "auth.verify" && runsOnV2(command.agent, deps)) return testOnV2(command.agent, command, deps)

  // ── auth verify (local, no daemon socket needed) ──
  /* v8 ignore start -- auth verify/switch: tested in daemon-cli.test.ts but v8 traces differ in CI @preserve */
  if (command.kind === "auth.verify") {
    const progress = createHumanCommandProgress(deps, "auth verify")
    const useTTYBoard = deps.isTTY ?? process.stdout.isTTY === true
    const renderTTYBoard = (items: HumanReadinessItem[]): string => {
      const snapshot = buildHumanReadinessSnapshot({
        agent: command.agent,
        title: "Provider health",
        items,
      })
      return renderHumanReadinessBoard({
        agent: command.agent,
        title: "Provider health",
        subtitle: "Checked live just now.",
        snapshot,
        isTTY: true,
        columns: deps.stdoutColumns ?? process.stdout.columns,
      }).trimEnd()
    }
    const writeMessage = (message: string): string => {
      progress.end()
      deps.writeStdout(message)
      return message
    }
    try {
      progress.startPhase("reading provider credentials")
      const poolResult = await refreshProviderCredentialPool(command.agent, {
        onProgress: (message) => progress.updateDetail(message),
      })
      if (!poolResult.ok) {
        deps.setExitCode?.(1)
        progress.completePhase("reading provider credentials", poolResult.reason)
        const message = `vault unavailable: ${poolResult.error}\n${vaultUnlockReplaceRecoverFix(command.agent, "Then retry 'ouro auth verify'.")}`
        if (useTTYBoard) {
          return writeMessage(renderTTYBoard([{
            key: "vault",
            title: "Provider vault",
            status: "locked",
            summary: message,
            detailLines: [],
            actions: [
              {
                label: `Unlock ${command.agent}'s vault`,
                actor: "human-required",
                command: `ouro vault unlock --agent ${command.agent}`,
                recommended: true,
              },
            ],
          }]))
        }
        return writeMessage(message)
      }
      const providerCount = Object.keys(poolResult.pool.providers).length
      progress.completePhase("reading provider credentials", `${providerCount} provider${providerCount === 1 ? "" : "s"}`)
      if (command.provider) {
        const record = poolResult.pool.providers[command.provider]
        if (!record) {
          deps.setExitCode?.(1)
          const message = `${command.provider}: missing. Run \`ouro auth --agent ${command.agent} --provider ${command.provider}\`.`
          if (useTTYBoard) {
            return writeMessage(renderTTYBoard([{
              key: `provider:${command.provider}`,
              title: command.provider,
              status: "needs credentials",
              summary: `${command.provider}: missing`,
              detailLines: [],
              actions: [
                {
                  label: `Authenticate ${command.provider}`,
                  actor: "human-required",
                  command: `ouro auth --agent ${command.agent} --provider ${command.provider}`,
                  recommended: true,
                },
              ],
            }]))
          }
          return writeMessage(message)
        }
        progress.startPhase(`verifying ${command.provider}`)
        const status = await verifyProviderCredentials(command.provider, {
          [command.provider]: { ...record.config, ...record.credentials },
        }, {
          sleep: deps.sleep,
          ...createProviderPingProgressReporter(
            { provider: command.provider },
            (message) => progress.updateDetail(message),
          ),
        })
        if (status !== "ok") deps.setExitCode?.(1)
        progress.completePhase(`verifying ${command.provider}`, status)
        const message = useTTYBoard
          ? renderTTYBoard([authVerifyItemFor(command.agent, command.provider, status)])
          : `${command.provider}: ${status}`
        return writeMessage(message)
      }
      const lines: string[] = []
      const items: HumanReadinessItem[] = []
      const entries = Object.entries(poolResult.pool.providers) as Array<[AgentProvider, ProviderCredentialRecord]>
      if (entries.length > 0) {
        progress.startPhase("verifying providers")
      }
      for (const [p, record] of entries) {
        const status = await verifyProviderCredentials(p, {
          [p]: { ...record.config, ...record.credentials },
        }, {
          sleep: deps.sleep,
          ...createProviderPingProgressReporter(
            { provider: p },
            (message) => progress.updateDetail(message),
          ),
        })
        const line = `${p}: ${status}`
        lines.push(line)
        items.push(authVerifyItemFor(command.agent, p, status))
        progress.updateDetail(line)
      }
      if (entries.length > 0) {
        progress.completePhase("verifying providers", `${entries.length} checked`)
      }
      if (lines.length === 0) {
        lines.push(`no provider credentials in ${command.agent}'s vault`)
        items.push({
          key: "provider:none",
          title: "Providers",
          status: "missing",
          summary: `no provider credentials in ${command.agent}'s vault`,
          detailLines: [],
          actions: [],
        })
      }
      const message = useTTYBoard ? renderTTYBoard(items) : lines.join("\n")
      return writeMessage(message)
    } catch (error) {
      progress.end()
      throw error
    }
  }

  /* v8 ignore stop */

  // ── voice join / leave / status (local audio lane; no daemon socket, control is a local unix socket) ──
  if (command.kind === "voice.join" || command.kind === "voice.leave" || command.kind === "voice.status") {
    const voice = await import("../../senses/voice/local-audio-join")
    const voiceDeps = voice.defaultLocalAudioJoinDeps()
    let message: string
    if (command.kind === "voice.join") {
      // A notice sent before the voice session starts reads the process's own agent.
      setAgentName(command.agent)
      const summary = await voice.runLocalAudioJoin({ ...command.request, agentName: command.agent }, voiceDeps)
      message = `Local audio session ${summary.callSid} ended (${summary.reason}) after ${Math.round(summary.durationMs / 1000)}s.`
    } else if (command.kind === "voice.leave") {
      message = await voice.runLocalAudioLeave(command.agent, voiceDeps)
    } else {
      message = await voice.runLocalAudioStatus(command.agent, voiceDeps)
    }
    deps.writeStdout(message)
    return message
  }

  // ── whoami (local, no daemon socket needed) ──
  if (command.kind === "whoami") {
    const formatWhoami = (agentName: string, homePath: string, bonesVersion: string): string => {
      if (!ttyBoardEnabled(deps)) {
        return [
          `agent: ${agentName}`,
          `home: ${homePath}`,
          `bones: ${bonesVersion}`,
        ].join("\n")
      }
      return renderCommandBoard(deps, {
        title: "Identity",
        subtitle: "Who is speaking from this terminal right now.",
        summary: "This is the agent bundle and runtime currently in play.",
        sections: [
          {
            title: "Agent",
            lines: [
              `agent: ${agentName}`,
              `home: ${homePath}`,
              `bones: ${bonesVersion}`,
            ],
          },
        ],
      })
    }
    if (command.agent) {
      const agentRoot = path.join(getAgentBundlesRoot(), `${command.agent}.ouro`)
      const message = formatWhoami(command.agent, agentRoot, getRuntimeMetadata().version)
      deps.writeStdout(message)
      return message
    }
    try {
      if (deps.whoamiInfo) {
        try {
          const info = deps.whoamiInfo()
          const message = formatWhoami(info.agentName, info.homePath, info.bonesVersion)
          deps.writeStdout(message)
          return message
        } catch {
          // Fall through to shared agent selection when no runtime identity is available.
        }
      }
      const resolvedAgent = await resolveMissingAgentName(deps, "return-message")
      if (!resolvedAgent.ok) {
        if (resolvedAgent.code === "which-agent") deps.setExitCode?.(1)
        deps.writeStdout(resolvedAgent.message)
        return resolvedAgent.message
      }
      const agentRoot = path.join(getAgentBundlesRoot(), `${resolvedAgent.agent}.ouro`)
      const message = formatWhoami(resolvedAgent.agent, agentRoot, getRuntimeMetadata().version)
      deps.writeStdout(message)
      return message
    } catch {
      const message = noAgentsFoundMessage()
      deps.writeStdout(message)
      return message
    }
  }

  // ── mailbox (local: each command runs the action ouro-actions generated it from) ──
  if (command.kind === "mailbox.action") {
    let result: Awaited<ReturnType<typeof runMailboxAction>>
    try {
      result = await runMailboxAction(command.action, command.input, { agent: command.agent, socketPath: deps.socketPath, ...(command.dryRun ? { dryRun: true } : {}) })
    } catch (error) {
      // A refusal fails the command with its card's code, which the CLI prints as its last stderr line; a code the
      // mailbox commands don't answer with fails it as an error.
      if (!(error instanceof MailboxDoorError)) throw error
      throw MAILBOX_CLI_REFUSAL_CODES.has(error.code) ? Object.assign(new Error(error.message), { code: error.code }) : new Error(error.message)
    }
    const message = command.json ? JSON.stringify(result) : renderMailboxResult(command.action, result)
    deps.writeStdout(message)
    return message
  }

  // ── mailbox handle set (local: the owner names whose messages answer a person's letters) ──
  if (command.kind === "mailbox.handle.set") {
    const bundlesRoot = deps.bundlesRoot ?? /* v8 ignore next -- production default @preserve */ getAgentBundlesRoot()
    let message: string
    try {
      message = await setAnsweringHandle(path.join(bundlesRoot, `${command.agent}.ouro`), command.person, command.handle)
    } catch (error) {
      // A refusal the card names keeps its code; anything else is a failure, not a refusal.
      const code = (error as { code?: unknown }).code
      if (typeof code === "string" && HANDLE_SET_REFUSAL_CODES.has(code)) throw error
      throw new Error((error as Error).message)
    }
    deps.writeStdout(message)
    return message
  }

  // ── changelog (local, no daemon socket needed) ──
  if (command.kind === "changelog") {
    try {
      const changelogPath = deps.getChangelogPath
        ? deps.getChangelogPath()
        : getChangelogPath()
      const raw = fs.readFileSync(changelogPath, "utf-8")
      const parsed = JSON.parse(raw) as
        | Array<{ version: string; date?: string; changes?: string[] }>
        | { versions?: Array<{ version: string; date?: string; changes?: string[] }> }
      const entries = Array.isArray(parsed) ? parsed : (parsed.versions ?? [])
      let filtered = entries
      if (command.from) {
        const fromVersion = command.from
        filtered = entries.filter((e) => semver.valid(e.version) && semver.gt(e.version, fromVersion))
      }
      if (filtered.length === 0) {
        const message = "no changelog entries found."
        deps.writeStdout(message)
        return message
      }
      const lines: string[] = []
      for (const entry of filtered) {
        lines.push(`## ${entry.version}${entry.date ? ` (${entry.date})` : ""}`)
        if (entry.changes) {
          for (const change of entry.changes) {
            lines.push(`- ${change}`)
          }
        }
        lines.push("")
      }
      const message = lines.join("\n").trim()
      deps.writeStdout(message)
      return message
    } catch {
      const message = "no changelog entries found."
      deps.writeStdout(message)
      return message
    }
  }

  // ── thoughts (local, no daemon socket needed) ──
  if (command.kind === "thoughts") {
    try {
      /* v8 ignore next -- production fallback: tests always inject bundlesRoot via createTmpBundle @preserve */
      const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
      const agentRoot = path.join(bundlesRoot, `${command.agent}.ouro`)
      const sessionFilePath = getPrivateRuntimeSessionPath(agentRoot)
      if (command.json) {
        try {
          const raw = fs.readFileSync(sessionFilePath, "utf-8")
          deps.writeStdout(raw)
          return raw
        } catch {
          const message = "no private-runtime session found"
          deps.writeStdout(message)
          return message
        }
      }
      const turns = parsePrivateRuntimeSession(sessionFilePath)
      const message = formatThoughtTurns(turns, command.last ?? 10)
      deps.writeStdout(message)
      if (command.follow) {
        deps.writeStdout("\n\n--- following (ctrl+c to stop) ---\n")
        /* v8 ignore start -- callback tested via followThoughts unit tests @preserve */
        const stop = followThoughts(sessionFilePath, (formatted) => {
          deps.writeStdout("\n" + formatted)
        })
        /* v8 ignore stop */
        // Block until process exit; cleanup watcher on SIGINT/SIGTERM, or once nobody reads what it prints
        return new Promise<string>((resolve) => {
          const cleanup = () => { stop(); resolve(message) }
          process.stdout.once("error", cleanup)
          process.once("SIGINT", cleanup)
          process.once("SIGTERM", cleanup)
        })
      }
      return message
    } catch {
      const message = "error: no agent context — use --agent <name> to specify"
      deps.writeStdout(message)
      return message
    }
  }

  // ── attention queue (local, no daemon socket needed) ──
  /* v8 ignore start -- CLI attention handler: requires real obligation store on disk @preserve */
  if (command.kind === "attention.list" || command.kind === "attention.show" || command.kind === "attention.history") {
    try {
      const { listActiveReturnObligations, readReturnObligation } = await import("../../arc/obligations")

      if (command.kind === "attention.list") {
        const obligations = listActiveReturnObligations(command.agent)
        if (obligations.length === 0) {
          const message = "nothing held — attention queue is empty"
          deps.writeStdout(message)
          return message
        }
        const lines = obligations.map((o) =>
          `[${o.id}] ${o.origin.friendId} via ${o.origin.channel}/${o.origin.key} — ${o.delegatedContent.slice(0, 60)}${o.delegatedContent.length > 60 ? "..." : ""} (${o.status})`)
        const message = lines.join("\n")
        deps.writeStdout(message)
        return message
      }

      if (command.kind === "attention.show") {
        const obligation = readReturnObligation(command.agent, (command as Extract<OuroCliCommand, { kind: "attention.show" }>).id)
        if (!obligation) {
          const message = `no obligation found with id ${(command as Extract<OuroCliCommand, { kind: "attention.show" }>).id}`
          deps.writeStdout(message)
          return message
        }
        const message = JSON.stringify(obligation, null, 2)
        deps.writeStdout(message)
        return message
      }

      // attention.history: show returned obligations
      const { getReturnObligationsDir } = await import("../../arc/obligations")
      const obligationsDir = getReturnObligationsDir(command.agent)
      let attEntries: string[] = []
      try { attEntries = fs.readdirSync(obligationsDir) } catch { /* empty */ }
      const returned = attEntries
        .filter((e) => e.endsWith(".json"))
        .map((e) => { try { return JSON.parse(fs.readFileSync(path.join(obligationsDir, e), "utf-8")) } catch { return null } })
        .filter((o): o is any => o?.status === "returned")
        .sort((a: any, b: any) => (b.returnedAt ?? 0) - (a.returnedAt ?? 0))
        .slice(0, 20)

      if (returned.length === 0) {
        const message = "no surfacing history yet"
        deps.writeStdout(message)
        return message
      }
      const lines = returned.map((o: any) => {
        const when = o.returnedAt ? new Date(o.returnedAt).toISOString() : "unknown"
        return `[${o.id}] → ${o.origin.friendId} via ${o.returnTarget ?? "unknown"} at ${when}`
      })
      const message = lines.join("\n")
      deps.writeStdout(message)
      return message
    } catch {
      const message = "error: no agent context — use --agent <name> to specify"
      deps.writeStdout(message)
      return message
    }
  }
  /* v8 ignore stop */

  // ── work card (local, no daemon socket needed) ──
  if (command.kind === "work.card") {
    const { buildWorkCard, formatWorkCardText } = await import("../work-card")
    if (!command.agent) throw new Error("work card requires --agent <name>")
    const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
    const agentRoot = deps.agentBundleRoot ?? path.join(bundlesRoot, `${command.agent}.ouro`)
    const card = buildWorkCard(command.agent, agentRoot)
    const message = command.format === "json" ? JSON.stringify(card, null, 2) : formatWorkCardText(card)
    deps.writeStdout(message)
    return message
  }

  // ── context-loss Sentinel (local, no daemon socket needed) ──
  if (command.kind === "work.sentinel" || command.kind === "work.sentinel.refresh") {
    const {
      formatContextLossSentinelJson,
      formatContextLossSentinelText,
      readContextLossSentinelView,
      refreshContextLossSentinel,
    } = await import("../context-loss-sentinel")
    if (!command.agent) throw new Error("work sentinel requires --agent <name>")
    const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
    const agentRoot = deps.agentBundleRoot ?? path.join(bundlesRoot, `${command.agent}.ouro`)
    if (command.kind === "work.sentinel.refresh") {
      await refreshProviderCredentialPool(command.agent, { preserveCachedOnFailure: true })
    }
    const sentinel = command.kind === "work.sentinel.refresh"
      ? await refreshContextLossSentinel(command.agent, agentRoot, { trigger: "manual_cli", homeDir: deps.homeDir })
      : readContextLossSentinelView(agentRoot, { limit: 20 })
    const message = command.format === "json"
      ? formatContextLossSentinelJson(sentinel)
      : formatContextLossSentinelText(sentinel)
    deps.writeStdout(message)
    return message
  }

  // ── private runtime status (local, no daemon socket needed) ──
  /* v8 ignore start -- private status handler: requires real agent state on disk @preserve */
  if (command.kind === "private.status") {
    try {
      const agentRoot = deps.agentBundleRoot ?? getAgentRoot(command.agent)
      const { buildInnerStatusOutput } = await import("./inner-status")
      const { parseCadenceToMs: parseCadenceMs, DEFAULT_CADENCE_MS } = await import("./cadence")
      const { parseFrontmatter } = await import("../../util/frontmatter")
      const { listActiveReturnObligations } = await import("../../arc/obligations")
      const { resolveDeskRecordPaths } = await import("../../mind/record-paths")

      // Read runtime state from the persisted historical session location.
      const innerSessionPath = getPrivateRuntimeSessionPath(agentRoot)
      const runtimeJsonPath = path.join(path.dirname(innerSessionPath), "runtime.json")
      let runtimeState: import("./inner-status").InnerRuntimeState | null = null
      try {
        const raw = fs.readFileSync(runtimeJsonPath, "utf-8")
        runtimeState = JSON.parse(raw)
      } catch { /* missing or corrupt — will show "unknown" */ }

      // Read canonical Desk record summary
      const recordPaths = resolveDeskRecordPaths(agentRoot)
      const recordSummary: import("./inner-status").RecordSummary = { diaryFactCount: 0, noteCount: 0 }
      try {
        const rawFacts = fs.readFileSync(recordPaths.factsPath, "utf-8")
        recordSummary.diaryFactCount = rawFacts.split(/\r?\n/).filter((line) => line.trim().length > 0).length
      } catch { /* missing facts file — count stays zero */ }
      try {
        recordSummary.noteCount = fs.readdirSync(recordPaths.notesRoot, { withFileTypes: true })
          .filter((e) => e.isFile() && !e.name.startsWith(".") && e.name.endsWith(".md"))
          .length
      } catch { /* missing notes dir — count stays zero */ }

      // Read heartbeat cadence
      let heartbeat: import("./inner-status").HeartbeatInfo | null = null
      try {
        const habitsDir = path.join(agentRoot, "habits")
        const heartbeatPath = path.join(habitsDir, "heartbeat.md")
        let cadenceMs = DEFAULT_CADENCE_MS
        if (fs.existsSync(heartbeatPath)) {
          const heartbeatContent = fs.readFileSync(heartbeatPath, "utf-8")
          const lines = heartbeatContent.split(/\r?\n/)
          if (lines[0]?.trim() === "---") {
            const closing = lines.findIndex((line, index) => index > 0 && line.trim() === "---")
            if (closing !== -1) {
              const rawFrontmatter = lines.slice(1, closing).join("\n")
              const frontmatter = parseFrontmatter(rawFrontmatter)
              const parsedCadence = parseCadenceMs(frontmatter.cadence)
              if (parsedCadence !== null) cadenceMs = parsedCadence
            }
          }
        }
        let lastCompletedAt: number | null = null
        if (runtimeState?.lastCompletedAt) {
          const ms = new Date(runtimeState.lastCompletedAt).getTime()
          if (!Number.isNaN(ms)) lastCompletedAt = ms
        }
        heartbeat = { cadenceMs, lastCompletedAt }
      } catch { /* no habits — heartbeat unknown */ }

      // Attention count
      const activeObligations = listActiveReturnObligations(command.agent)

      const statusPayload = {
        agentName: command.agent,
        runtimeState,
        recordSummary,
        heartbeat,
        attentionCount: activeObligations.length,
        now: Date.now(),
      }
      const statusOutput = command.json
        ? `${JSON.stringify(statusPayload, null, 2)}\n`
        : buildInnerStatusOutput(statusPayload)
      deps.writeStdout(statusOutput)
      return statusOutput
    } catch {
      const message = "error: no agent context — use --agent <name> to specify"
      deps.writeStdout(message)
      return message
    }
  }
  /* v8 ignore stop */

  // ── session list (local, no daemon socket needed) ──
  if (command.kind === "session.list") {
    if (runsOnV2(command.agent, deps)) return await runOnV2(command.agent, "sessions", command.json ? ["--json"] : [], "its conversations can't be listed", deps)
    /* v8 ignore start -- production default: requires full identity setup @preserve */
    const scanner = deps.scanSessions ?? (async () => [] as SessionEntry[])
    /* v8 ignore stop */
    const sessions = await scanner(command.agent)
    if (sessions.length === 0) {
      const message = "no active sessions"
      deps.writeStdout(message)
      return message
    }
    const lines = sessions.map((s) =>
      `${s.friendId}  ${s.friendName}  ${s.channel}  ${s.lastActivity}`,
    )
    const message = lines.join("\n")
    deps.writeStdout(message)
    return message
  }

  if (command.kind === "chat.connect" && deps.startChat) {
    let agent = command.agent
    // No agent specified — show selection
    /* v8 ignore start -- interactive agent selection: requires real promptInput + discovered agents @preserve */
    if (!agent) {
      const discovered = await Promise.resolve(
        deps.listDiscoveredAgents ? deps.listDiscoveredAgents() : defaultListDiscoveredAgents(),
      )
      if (discovered.length === 0) {
        deps.writeStdout("no agents found — run `ouro` to hatch one")
        return "no agents found"
      }
      if (discovered.length === 1) {
        agent = discovered[0]
      } else if (deps.promptInput && canAskPerson(deps)) {
        const prompt = `who do you want to talk to?\n${discovered.map((a, i) => `${i + 1}. ${a}`).join("\n")}\n`
        const answer = await deps.promptInput(prompt)
        agent = discovered.includes(answer) ? answer : discovered[parseInt(answer, 10) - 1]
        if (!agent) {
          deps.writeStdout("invalid selection")
          return "invalid selection"
        }
      } else {
        const message = `who do you want to talk to? ${discovered.join(", ")} (use: ouro chat <agent>)`
        deps.setExitCode?.(1)
        deps.writeStdout(message)
        return message
      }
    }
    /* v8 ignore stop */
    if (await openV2Chat(agent, deps)) return ""
    await ensureDaemonRunning(deps)
    // Check provider health before launching chat — fail fast with
    // actionable guidance instead of erroring mid-conversation.
    const health = await checkProviderHealthBeforeChat(agent, deps)
    if (!health.ok) return health.output
    await deps.startChat(agent)
    return ""
  }

  if (command.kind === "hatch.start") {
    // Route through serpent guide when no explicit hatch args were provided
    const hasExplicitHatchArgs = !!(command.agentName || command.humanName || command.provider || command.credentials || command.answersFile)
    if (deps.runSerpentGuide && !hasExplicitHatchArgs) {
      if (ttyBoardEnabled(deps)) {
        deps.writeStdout(renderCommandBoard(deps, {
          title: "Hatch an agent",
          subtitle: "Let’s set up a new agent.",
          summary: "Ouro will walk through the essentials, then hand the conversation to the specialist.",
          sections: [
            {
              title: "Flow",
              lines: [
                "1. Choose a provider and sign in, or give its API key.",
                "2. Pick a name and vibe.",
                "3. Bring your agent online and say hello.",
              ],
            },
          ],
        }))
      }
      return hatchWithGuide(deps)
    }

    const hatchRunner = deps.runHatchFlow
    if (!hatchRunner) {
      const response = await deps.sendCommand(deps.socketPath, { kind: "hatch.start" })
      const message = response.summary ?? response.message ?? (response.ok ? "ok" : `error: ${response.error ?? "unknown error"}`)
      deps.writeStdout(message)
      return message
    }

    // Read once, here: a pipe can't be read twice.
    const answers: HatchAnswers = command.answersFile ? readHatchAnswers(command.answersFile) : {}
    if (answers.forOuroV2) return handHatchToOuroV2(command, answers, deps)
    if (await hatchesOnV2(deps, false, command.provider ?? answers.provider)) return hatchOnV2(command, answers, deps)

    const hatchInput = await resolveHatchInput(command, answers, deps)
    const result = await hatchRunner(hatchInput)

    await performSystemSetup(deps)

    const daemonResult = await ensureDaemonRunning(deps)

    if (deps.startChat && !command.noChat) {
      const health = await checkProviderHealthBeforeChat(hatchInput.agentName, deps)
      if (!health.ok) return health.output
      await deps.startChat(hatchInput.agentName)
      return ""
    }

    return writeCommandOutcome(deps, {
          title: "Hatch complete",
          subtitle: `${hatchInput.agentName} just arrived.`,
          summary: `${hatchInput.agentName} is ready for first contact.`,
          sections: [
            {
              title: "What changed",
              lines: [
                `Bundle: ${result.bundleRoot}`,
                `Specialist identity: ${result.selectedIdentity}`,
                `Runtime status: ${daemonResult.message}`,
              ],
            },
        {
          title: "Next moves",
          lines: [
            `Talk to them with ${ouroCommand(deps)} chat ${hatchInput.agentName}.`,
            `Use ${ouroCommand(deps)} connect --agent ${hatchInput.agentName} to bring more capabilities online.`,
          ],
        },
      ],
      fallbackLines: [
        `hatched ${hatchInput.agentName} at ${result.bundleRoot} using specialist identity ${result.selectedIdentity}; ${daemonResult.message}`,
      ],
    })
  }

  // ── doctor (local, no daemon socket needed) ──
  if (command.kind === "doctor") {
    const doctorDeps = {
      /* v8 ignore start -- thin fs wrappers tested via doctor.test.ts with injected deps @preserve */
      existsSync: (p: string) => fs.existsSync(p),
      readFileSync: (p: string) => fs.readFileSync(p, "utf-8"),
      readdirSync: (p: string) => fs.readdirSync(p),
      statSync: (p: string) => fs.statSync(p),
      lstatSync: (p: string) => fs.lstatSync(p),
      realpathSync: (p: string) => fs.realpathSync(p),
      /* v8 ignore stop */
      checkSocketAlive: deps.checkSocketAlive,
      fetchImpl: deps.fetchImpl ?? fetch,
      socketPath: deps.socketPath,
      bundlesRoot: deps.bundlesRoot ?? getAgentBundlesRoot(),
      daemonLogsDir: path.join(getOuroCliHome(deps.homeDir), "daemon", "logs"),
      homedir: os.homedir(),
      envPath: process.env.PATH ?? "",
      platform: process.platform,
      macUpdates: deps.readMacUpdates,
      observeHostedMailAuthority: async (agentName: string) => {
        const resolved = resolveHostedMailAuthority(agentName)
        if (!resolved.ok) return { ok: false as const, definitive: true, detail: resolved.error }
        try {
          return { ok: true as const, observation: await resolved.authority.observeMessageIndexAuthority(agentName) }
        } catch (error) {
          const statusCode = typeof error === "object" && error !== null && "statusCode" in error
            ? (error as { statusCode?: unknown }).statusCode
            : undefined
          return {
            ok: false as const,
            definitive: statusCode === 401 || statusCode === 403 || statusCode === 404,
            detail: error instanceof Error ? error.message : String(error),
          }
        }
      },
    }
    if (command.category && command.agent && runsOnV2(command.agent, deps)) {
      throw new Error(`${command.agent} runs on ouro-v2, whose checks have no categories. Run: ouro doctor --agent ${shellArg(command.agent)}`)
    }
    const v2Doctor = await v2DoctorScope(command.agent, command.category, deps)
    const doctorResult = v2Doctor
      ? await runDoctorChecks(doctorDeps, { v2: v2Doctor, ...(command.category ? { category: command.category } : {}) })
      : command.category
        ? await runDoctorChecks(doctorDeps, { category: command.category })
        : await runDoctorChecks(doctorDeps)
    if (command.category && doctorResult.categories.length === 0) {
      const message = `unknown doctor category '${command.category}'. known categories: CLI, Daemon, Agents, Senses, Habits, Security, Trips, Mailroom, Friends, Disk.\n`
      deps.writeStdout(message)
      return message
    }
    const output = command.json
      ? `${JSON.stringify(doctorResult, null, 2)}\n`
      : formatDoctorOutput(doctorResult)
    deps.writeStdout(output)
    emitNervesEvent({
      component: "daemon",
      event: "daemon.doctor_run",
      message: "ouro doctor completed",
      meta: { passed: doctorResult.summary.passed, warnings: doctorResult.summary.warnings, failed: doctorResult.summary.failed, strict: command.strict ?? false },
    })
    if (command.strict && (doctorResult.summary.warnings > 0 || doctorResult.summary.failed > 0)) {
      throw new Error(`doctor --strict: ${doctorResult.summary.warnings} warning${doctorResult.summary.warnings === 1 ? "" : "s"} and ${doctorResult.summary.failed} failure${doctorResult.summary.failed === 1 ? "" : "s"}`)
    }
    return output
  }

  // ── sync: fetch, merge and push one bundle now ──
  if (command.kind === "sync") {
    return executeSync(command.agent, deps)
  }

  // ── clone: clone an agent bundle from a git remote ──
  if (command.kind === "clone") {
    const shown = withoutSignIn(command.remote)
    emitNervesEvent({
      component: "daemon",
      event: "daemon.clone_start",
      message: "starting agent bundle clone",
      meta: { remote: shown, agent: command.agent },
    })

    // 1. Check git is installed
    emitNervesEvent({ component: "daemon", event: "daemon.clone_git_check", message: "checking git installation", meta: {} })
    try {
      execFileSync("git", ["--version"], { stdio: "pipe" })
    } catch (err) {
      const guide = "git is not installed -- install it from https://git-scm.com\nOn macOS: brew install git\nOn Ubuntu/Debian: sudo apt install git\nOn Windows: download from https://git-scm.com/download/win"
      if (!deps.installPortableGit) {
        return returnCliFailure(deps, guide)
      }
      deps.writeStdout("git is not installed; installing a portable git (ouro git install)...")
      const installed = await installPortableGitForCli(deps, false)
      if (!installed.ok) {
        return returnCliFailure(deps, `${installed.text}\n${guide}`)
      }
      deps.writeStdout(installed.text)
    }

    // 2. Infer agent name
    const agentName = command.agent ?? inferAgentNameFromRemote(command.remote)
    const bundlesRoot = deps.bundlesRoot ?? getAgentBundlesRoot()
    const targetPath = path.join(bundlesRoot, agentName + ".ouro")

    // One that an earlier try left here goes on from there.
    if (runsOnV2(agentName, deps) && await ouroV2Clones(agentName, deps)) return bringWithOuroV2(command, agentName, deps)

    // 3. Check target path does not exist
    if (fs.existsSync(targetPath)) {
      return returnCliFailure(deps, `${targetPath} already exists. Remove it first or use --agent to pick a different name.`)
    }

    // 4. Check remote accessible
    emitNervesEvent({ component: "daemon", event: "daemon.clone_remote_check", message: "checking remote accessibility", meta: { remote: shown } })
    let refs = ""
    try {
      refs = execFileSync("git", ["ls-remote", "--exit-code", command.remote], { stdio: "pipe", timeout: 15000 }).toString()
    } catch (lsErr) {
      const stderr = (lsErr as { stderr?: Buffer })?.stderr?.toString() ?? ""
      const isAuth = stderr.includes("Authentication failed")
        || stderr.includes("could not read Username")
        || stderr.includes("terminal prompts disabled")
        || stderr.includes("403")
        || stderr.includes("401")
      const hint = isAuth
        ? `authentication failed for: ${shown}\nSet up credentials first:\n  gh auth login          (GitHub repos)\n  git config credential.helper store   (other hosts)`
        : `could not reach remote: ${shown}\nCheck the URL and your network connection.`
      return returnCliFailure(deps, hint)
    }

    // Only ouro-v2 leaves its copies' notes there.
    if (refs.includes("refs/ouro/copies/") && await ouroV2Clones(agentName, deps)) return bringWithOuroV2(command, agentName, deps)

    // 5. Clone
    emitNervesEvent({ component: "daemon", event: "daemon.clone_git_clone", message: "cloning agent bundle", meta: { remote: shown, targetPath } })
    const gitClone = (): void => {
      try {
        execFileSync("git", ["clone", command.remote, targetPath], { stdio: "pipe" })
      } catch (error) {
        throw new Error(withoutSignIn((error as Error).message))
      }
    }
    gitClone()
    // One whose copies left no notes, as with its sync off, shows only now. ouro-v2 starts afresh: it makes sure first that
    // no other copy, here or on the computer that runs it, would answer the same people. This one goes before anything that
    // can fail or be stopped, or the next try would take it for one ouro-v2 had checked.
    const forV2 = runsOnV2(agentName, deps)
    if (forV2) {
      (await import("./portable-git-install")).removeTree(targetPath)
      if (await ouroV2Clones(agentName, deps)) return bringWithOuroV2(command, agentName, deps)
      gitClone()
    }
    if (command.stoppedThere) {
      (await import("./portable-git-install")).removeTree(targetPath)
      return returnCliFailure(deps, `--stopped-there is for an agent on ouro-v2, and ${forV2 || refs.includes("refs/ouro/copies/") ? "the ouro-v2 here is too old to take it: run ouro update first" : `nothing in ${shown} says this one is`}. Nothing was kept here.`)
    }

    // 6. Create machine identity
    loadOrCreateMachineIdentity()
    emitNervesEvent({ component: "daemon", event: "daemon.clone_identity_created", message: "machine identity created", meta: {} })

    // 7. Enable sync in agent.json
    const agentJsonPath = path.join(targetPath, "agent.json")
    let syncEnabled = false
    let needsPush = false
    let hasVault = false
    if (fs.existsSync(agentJsonPath)) {
      const read = (): Record<string, unknown> => JSON.parse(fs.readFileSync(agentJsonPath, "utf-8")) as Record<string, unknown>
      let config = read()
      // git checked out the remote's default branch. Syncing another one from there would push the wrong history to it.
      const branch = (config.sync as { branch?: unknown } | null | undefined)?.branch
      if (typeof branch === "string" && branch) {
        try {
          execFileSync("git", ["-C", targetPath, "switch", branch], { stdio: "pipe" })
        } catch {
          (await import("./portable-git-install")).removeTree(targetPath)
          return returnCliFailure(deps, `${agentName}'s agent.json says it syncs the branch ${branch}, and the remote has no such branch. Nothing was kept here. On a machine that has ${agentName}, push that branch or correct sync.branch in agent.json, then run this again.`)
        }
        config = read()
      }
      const sync = typeof config.sync === "object" && config.sync !== null ? config.sync as Record<string, unknown> : {}
      // Written only when it changes something: the write is pushed to every other copy of the agent.
      needsPush = sync.enabled !== true || (sync.remote ?? "origin") !== "origin"
      if (needsPush) {
        config.sync = { ...sync, enabled: true, remote: "origin" }
        fs.writeFileSync(agentJsonPath, JSON.stringify(config, null, 2) + "\n")
      }
      syncEnabled = true
      hasVault = Boolean(config.vault)
      emitNervesEvent({ component: "daemon", event: "daemon.clone_sync_enabled", message: "sync enabled in agent.json", meta: { agentName } })
    } else {
      emitNervesEvent({ level: "warn", component: "daemon", event: "daemon.clone_no_agent_json", message: "cloned repo has no agent.json — may not be a valid bundle", meta: { agentName, targetPath } })
    }

    // 8. Output success message
    emitNervesEvent({ component: "daemon", event: "daemon.clone_complete", message: "clone complete", meta: { agentName, targetPath } })
    const syncSummary = needsPush ? await pushAgentBundleAfterCliMutation(agentName, deps) : null
    const syncMsg = syncEnabled ? "\nsync enabled (remote: origin)" : "\nwarning: no agent.json found — this may not be a valid agent bundle"
    const syncPushMsg = syncSummary ? `\n${syncSummary}` : ""
    deps.writeStdout(`cloned ${agentName} to ${targetPath}${syncMsg}${syncPushMsg}`)

    // 9. Guided post-clone flow (when interactive)
    const onV2 = runsOnV2(agentName, deps)
    const name = shellArg(agentName)
    const startIt = onV2 ? ["up", "--agent", agentName] : ["up"]
    if (deps.promptInput && canAskPerson(deps)) {
      // Auth
      const authAnswer = await deps.promptInput(`\nSet up provider auth now? (y/n): `) ?? ""
      if (authAnswer.trim().toLowerCase() === "y") {
        emitNervesEvent({ component: "daemon", event: "daemon.clone_chain_auth", message: "chaining auth from clone flow", meta: { agentName } })
        try {
          await runOuroCli(["auth", "--agent", agentName], deps)
        /* v8 ignore start -- chained command failures: tested via interactive clone test, catch branches are defensive @preserve */
        } catch (e) {
          deps.writeStdout(`auth setup failed: ${e instanceof Error ? e.message : String(e)}\nYou can retry later with: ouro auth --agent ${agentName}`)
        }
        /* v8 ignore stop */
      }

      // Daemon
      const upAnswer = await deps.promptInput(onV2 ? `\nStart ${agentName} now? (y/n): ` : `\nStart the daemon now? (y/n): `) ?? ""
      if (upAnswer.trim().toLowerCase() === "y") {
        emitNervesEvent({ component: "daemon", event: "daemon.clone_chain_up", message: "chaining daemon start from clone flow", meta: { agentName } })
        try {
          await runOuroCli(startIt, deps)
        /* v8 ignore start -- chained command failures: defensive catch @preserve */
        } catch (e) {
          deps.writeStdout(`start failed: ${e instanceof Error ? e.message : String(e)}\nYou can retry later with: ouro ${startIt.map(shellArg).join(" ")}`)
        }
        /* v8 ignore stop */
      }

      await offerClaudeCode(agentName, deps)
    } else if (onV2) {
      deps.writeStdout(`\n${agentName} runs on ouro-v2. Next steps:\n${hasVault ? `  ouro vault unlock --agent ${name}\n` : ""}  ouro auth verify --agent ${name}    (no credential here yet: ouro auth --agent ${name})\n  ouro up --agent ${name}\n  ouro chat ${name}`)
    } else {
      deps.writeStdout(`\nnext steps:\n  ouro vault unlock --agent ${agentName}\n  ouro provider refresh --agent ${agentName}\n  ouro auth verify --agent ${agentName}\n  ouro up\n  ouro setup --tool claude-code --agent ${agentName}`)
    }

    /* v8 ignore start -- PATH hint: only fires inside npx, not testable in vitest @preserve */
    if (process.env.npm_execpath) {
      const shell = process.env.SHELL ? path.basename(process.env.SHELL) : ""
      const bashProfile = process.platform === "darwin" ? "~/.bash_profile" : "~/.bashrc"
      const sourceCmd = shell === "zsh" ? "source ~/.zshrc"
        : shell === "bash" ? `source ${bashProfile}`
        : shell === "fish" ? "source ~/.config/fish/config.fish"
        : "restart your shell"
      deps.writeStdout(`\ntip: if 'ouro' is not found, run: ${sourceCmd}`)
    }
    /* v8 ignore stop */

    return `clone complete: ${agentName}`
  }

  if (command.kind === "external.event.submit") {
    if (runsOnV2(command.agent, deps)) return submitEventOnV2(command, deps)
  }
  if (command.kind === "message.send") {
    const reply = await messageV2Agent(command, deps)
    if (reply !== null) return reply
    // The v1 queue, wake and offline fallback know only the actual sender, ouro-cli.
    delete command.caller
  }
  if (command.kind === "daemon.stop") {
    const stopped = await stopV2Agents(command, deps)
    if (stopped) {
      deps.writeStdout(stopped.text)
      if (!stopped.stopV1) return stopped.text
    }
  }
  const statusJson = command.kind === "daemon.status" && command.json === true
  const status = command.kind === "daemon.status" ? await v2MachineStatus(statusJson, deps, (message) => withUpdateStatusLine(message, deps)) : null
  if (typeof status === "string") {
    deps.writeStdout(status)
    return status
  }
  const daemonCommand = toDaemonCommand(command)
  let response: DaemonResponse
  try {
    response = await deps.sendCommand(deps.socketPath, daemonCommand)
    // launchd would start it again at once.
    if (command.kind === "daemon.stop") deps.unloadV1Job?.()
    // `ouro msg` is operator-driven and expects the recipient to process the
    // message now (vs. on next natural turn). message.send is queue-only as
    // of the 2026-05-11 fix; we explicitly fire private.wake to preserve the
    // historical CLI UX. Background callers (hooks, API) deliberately omit
    // this and let the agent pick up notifications on its next turn.
    if (command.kind === "message.send" && command.from === "ouro-cli") {
      const receiptId = daemonMessageReceiptId(response)
      await deps.sendCommand(deps.socketPath, {
        kind: "private.wake",
        agent: command.to,
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: receiptId
          ? `cli:message:${command.to}:${receiptId}`
          : `cli:message:${command.to}:unreceipted`,
        originRefs: [
          { kind: "cli-command", id: "ouro msg" },
          ...(receiptId ? [{ kind: "daemon-receipt", id: receiptId }] : []),
        ],
      } as DaemonCommand).catch(() => {})
    }
  } catch (error) {
    if (command.kind === "message.send") {
      const pendingPath = deps.fallbackPendingMessage(command)
      const message = `daemon unavailable; queued message fallback at ${pendingPath}`
      deps.writeStdout(message)
      return message
    }
    if (status && isDaemonTimeoutError(error)) {
      const detail = error instanceof Error ? error.message : String(error)
      const message = statusJson
        ? daemonTimeoutStatusJsonOutput(deps.socketPath, error)
        : `daemon status timed out: ${detail}`
      const withV2 = status(withVersionDrift(message, statusJson, deps, null))
      deps.writeStdout(withV2)
      return withV2
    }
    if (status && isDaemonUnavailableError(error)) {
      const message = statusJson
        ? daemonUnavailableStatusJsonOutput(deps.socketPath, deps.healthFilePath)
        : withUpdateStatusLine(daemonUnavailableStatusOutput(deps.socketPath, deps.healthFilePath), deps)
      const withV2 = status(withVersionDrift(message, statusJson, deps, null))
      deps.writeStdout(withV2)
      return withV2
    }
    if (command.kind === "daemon.stop" && isDaemonUnavailableError(error)) {
      deps.unloadV1Job?.()
      const message = "daemon not running"
      deps.writeStdout(message)
      return message
    }
    throw error
  }
  const fallbackMessage = response.summary ?? response.message ?? (response.ok ? "ok" : `error: ${response.error ?? "unknown error"}`)
  const message = status
    ? status(withVersionDrift(
      statusJson ? formatDaemonStatusJsonOutput(response) : withUpdateStatusLine(formatDaemonStatusOutput(response, fallbackMessage), deps),
      statusJson, deps, parseStatusPayload(response.data)?.overview.version ?? null,
    ))
    : command.kind === "habit.probe" && command.json
      ? habitProbeJsonResponse(response)
    : fallbackMessage
  deps.writeStdout(message)
  return message
}
