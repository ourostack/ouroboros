import * as fs from "fs"
import { checkBlueBubblesHostDeclared } from "../bluebubbles-host-account"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { DEFAULT_AGENT_SENSES, hasStaleWorkbenchBundleEntry, normalizeAppSessionsConfig, type AgentSensesConfig, type SenseName } from "../identity"
import { productSense, productSenseReadiness, productSenseRepairHint } from "../product/active"
import {
  confirmedAbsentRuntimeCredentialItems,
  readMachineRuntimeCredentialConfig,
  readRuntimeCredentialConfig,
  refreshMachineRuntimeCredentialConfig,
  refreshRuntimeCredentialConfig,
  type RuntimeCredentialConfigReadResult,
  type RuntimeCredentialConfig,
  type RuntimeCredentialItemKind,
} from "../runtime-credentials"
import { readProviderCredentialPool, type ProviderCredentialRecord } from "../provider-credentials"
import { getSenseInventory, type SenseRuntimeInfo, type SenseStatus } from "../sense-truth"
import { loadOrCreateMachineIdentity } from "../machine-identity"
import { shepherdConfigFacts, shepherdRepairHint } from "../shepherd-config"
import { readSnapshot, snapshotSummary } from "../../senses/app-sessions/store"
import { waitingStatusLines } from "../../senses/app-sessions/waiting-status"
import { DaemonProcessManager } from "./process-manager"
import { emitOwnershipChange, effectiveOwner, findRosterMachine, isSharedSense, mayRunSense, readLocalPresenceSettings, readPresenceForAgent } from "./presence"
import { A2A_DEFAULT_PATH, defaultA2APort, normalizeA2APath } from "../../a2a/config"
import { isWatchedSense, snapshotTurnsInFlight, type TurnsInFlightSnapshot } from "../../senses/turn-watch"
// HTTP health probe import intentionally removed — see the comment in
// listHealthProbes() for the 2026-05-11 incident context.
import type { SenseProbe } from "./health-monitor"
import type { ShepherdSenseStoppedProof } from "../shepherd/custody-types"

export interface DaemonSenseRow {
  agent: string
  sense: SenseName
  label: string
  enabled: boolean
  status: SenseStatus
  detail: string
  proofMethod?: string
  lastProofAt?: string
  proofAgeMs?: number
  lastFailure?: string
  failureLayer?: string
  recoveryAction?: string
  pendingRecoveryCount?: number
  failedRecoveryCount?: number
  oldestPendingRecoveryAt?: string
  oldestPendingRecoveryAgeMs?: number
  activeTurnCount?: number
  stalledTurnCount?: number
  oldestActiveTurnStartedAt?: string
  oldestActiveTurnAgeMs?: number
  /** Extra status lines under the row, such as each issue drain's last poll. */
  lines?: string[]
}

export interface DaemonSenseManagerLike {
  startAutoStartSenses(): Promise<void>
  triggerAutoStartSenses?(): void
  stopAll(): Promise<void>
  listSenseRows(): DaemonSenseRow[]
  listHealthProbes?(): SenseProbe[]
  listManagedPids?(): number[]
  shepherdStoppedProof?(agent: string): ShepherdSenseStoppedProof
  quiesceShepherd?(agent: string): Promise<ShepherdSenseStoppedProof>
  restartSense?(managedName: string): Promise<void>
  reviveSense?(agent: string, sense: string): Promise<DaemonSenseRow | null>
  reconcilePresence?(): Promise<void>
}

export interface DaemonSenseManagerOptions {
  agents: string[]
  bundlesRoot?: string
  /** Optional V8 heap cap in MB propagated to daemon-managed sense workers. */
  workerMaxOldSpaceMb?: number | null
  processManager?: {
    startAutoStartAgents(): Promise<void>
    triggerAutoStartAgents?(): void
    startAgent?(agent: string): Promise<void>
    restartAgent?(agent: string): Promise<void>
    resetAgentFailureState?(agent: string): void
    stopAll(): Promise<void>
    stopAgent?(agent: string): Promise<void>
    listAgentSnapshots(): Array<{ name: string; status: string; pid?: number | null; startedAt?: string | null; errorReason?: string | null }>
  }
  /**
   * Whether this machine runs a shared sense under the agent's presence
   * roster; null when presence does not apply (today's one-home behaviour).
   * Defaults to reading the bundle's roster and this machine's flag.
   */
  presenceOwner?: (agent: string, sense: string) => { owns: boolean; owner: string | null; ownerName?: string; waiting?: boolean } | null
  /** Whether presence is still on for this machine; defaults to `~/.ouro-cli/presence.json`. */
  presenceFlagOn?: () => boolean
  /** The clock Node's timers run on, in ms; it stops while the machine sleeps. Defaults to `performance.now`. */
  monotonicNow?: () => number
}

interface SenseConfigFacts {
  configured: boolean
  detail: string
  optional?: boolean
  /** BlueBubbles only: refused because the agent declares no iMessage host account. */
  hostRefused?: boolean
}

interface SenseRuntimeFacts {
  runtime?: "running" | "error"
  detail?: string
  proofMethod?: string
  lastProofAt?: string
  proofAgeMs?: number
  lastFailure?: string
  failureLayer?: string
  recoveryAction?: string
  pendingRecoveryCount?: number
  failedRecoveryCount?: number
  oldestPendingRecoveryAt?: string
  oldestPendingRecoveryAgeMs?: number
  activeTurnCount?: number
  stalledTurnCount?: number
  oldestActiveTurnStartedAt?: string
  oldestActiveTurnAgeMs?: number
}

interface AgentSenseContext {
  senses: AgentSensesConfig
  workbenchHasStaleBundleEntry: boolean
  facts: Record<SenseName, SenseConfigFacts>
}

const DEFAULT_TEAMS_PORT = 3978
const DEFAULT_BLUEBUBBLES_PORT = 18790
const DEFAULT_BLUEBUBBLES_WEBHOOK_PATH = "/bluebubbles-webhook"
const BLUEBUBBLES_RUNTIME_FRESHNESS_WINDOW_MS = 90_000
/**
 * The listener's 30 s sync loop refreshes its proof on every tick, even while a slow pass runs, and a pass that
 * hangs is abandoned after two minutes without progress. So a proof this daemon has watched stay unchanged this long means the loop
 * itself has stopped. Busy turns never hold it back.
 */
export const BLUEBUBBLES_STALE_PROOF_RESTART_MS = 10 * 60_000
/** Each restart that brings no fresh proof doubles the wait before the next, up to this many doublings. */
const BLUEBUBBLES_STALE_PROOF_MAX_DOUBLINGS = 3
const SENSE_CONFIG_RETRY_DELAYS_MS = [1_000, 2_000, 5_000, 10_000, 30_000, 60_000] as const
const WORKBENCH_RUNTIME_INJECTION_DETAIL = "runtime-injected by Workbench app; no agent.json entry required"
const WORKBENCH_STALE_BUNDLE_DETAIL = "stale agent.json Workbench entry; run 'ouro connect workbench' to clean it and use runtime injection"

function defaultSenses(): AgentSensesConfig {
  return {
    cli: { ...DEFAULT_AGENT_SENSES.cli },
    teams: { ...DEFAULT_AGENT_SENSES.teams },
    bluebubbles: { ...DEFAULT_AGENT_SENSES.bluebubbles },
    mail: { ...DEFAULT_AGENT_SENSES.mail },
    voice: { ...DEFAULT_AGENT_SENSES.voice },
    a2a: { ...DEFAULT_AGENT_SENSES.a2a },
    telegram: { ...DEFAULT_AGENT_SENSES.telegram },
    workbench: { ...DEFAULT_AGENT_SENSES.workbench },
    shepherd: { ...DEFAULT_AGENT_SENSES.shepherd },
    "app-sessions": { ...DEFAULT_AGENT_SENSES["app-sessions"] },
  }
}

function readAgentSenses(agentJsonPath: string): { senses: AgentSensesConfig; workbenchHasStaleBundleEntry: boolean } {
  const defaults = defaultSenses()

  let parsed: Record<string, unknown>
  try {
    parsed = JSON.parse(fs.readFileSync(agentJsonPath, "utf-8")) as Record<string, unknown>
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "channels",
      event: "channel.daemon_sense_agent_config_fallback",
      message: "using default senses because agent config could not be read",
      meta: {
        path: agentJsonPath,
        reason: error instanceof Error ? error.message : String(error),
      },
    })
    return { senses: defaults, workbenchHasStaleBundleEntry: false }
  }

  const rawSenses = parsed.senses
  const workbenchHasStaleBundleEntry = hasStaleWorkbenchBundleEntry(rawSenses, parsed.mcpServers)
  if (!rawSenses || typeof rawSenses !== "object" || Array.isArray(rawSenses)) {
    if (workbenchHasStaleBundleEntry) defaults.workbench = { enabled: true }
    return { senses: defaults, workbenchHasStaleBundleEntry }
  }

  for (const sense of ["cli", "teams", "bluebubbles", "mail", "voice", "a2a", "telegram", "workbench", "shepherd", "app-sessions"] as SenseName[]) {
    const rawSense = (rawSenses as Record<string, unknown>)[sense]
    if (!rawSense || typeof rawSense !== "object" || Array.isArray(rawSense)) {
      continue
    }
    const enabled = (rawSense as Record<string, unknown>).enabled
    if (typeof enabled === "boolean") {
      defaults[sense] = { enabled }
      const hostUsername = (rawSense as Record<string, unknown>).hostUsername
      // A missing or malformed host account stays unset, so BlueBubbles fails closed.
      if (sense === "bluebubbles" && typeof hostUsername === "string" && hostUsername.trim().length > 0) {
        defaults[sense] = { enabled, hostUsername: hostUsername.trim() }
      }
      // Config the app-sessions block rejects stays unset here; the sense itself reports the error when it runs.
      if (sense === "app-sessions") {
        try {
          defaults[sense] = { enabled, ...normalizeAppSessionsConfig(rawSense as Record<string, unknown>, agentJsonPath) }
        } catch {
          defaults[sense] = { enabled }
        }
      }
    }
  }

  if (workbenchHasStaleBundleEntry) {
    defaults.workbench = { enabled: true }
  }

  return { senses: defaults, workbenchHasStaleBundleEntry }
}

/** The app-sessions row's `ouro status` lines: sessions waiting on the owner, and a retired `issueDrains` notice. */
function appSessionsLines(agentRoot: string, config: { retiredIssueDrains?: true }, now: number): { lines?: string[] } {
  const lines = [
    ...waitingStatusLines(readSnapshot(agentRoot), now),
    ...(config.retiredIssueDrains ? ["issueDrains in agent.json is retired and no longer polled: Desk polls drains now, so move them to Desk's drain config, and wake delivery is Shepherd's (~/.config/shepherd/wakes.json; docs/app-sessions-sense.md)"] : []),
  ]
  return lines.length ? { lines } : {}
}

function textField(record: Record<string, unknown> | undefined, key: string): string {
  const value = record?.[key]
  return typeof value === "string" ? value.trim() : ""
}

function booleanField(record: Record<string, unknown> | undefined, key: string): boolean {
  return record?.[key] === true
}

function numberField(record: Record<string, unknown> | undefined, key: string, fallback: number): number {
  const value = record?.[key]
  return typeof value === "number" && Number.isFinite(value) ? value : fallback
}

function a2aMachineRuntimeConfig(agent: string): Record<string, unknown> | undefined {
  const runtimeConfig = readMachineRuntimeCredentialConfig(agent)
  const payload = runtimeConfig.ok ? runtimeConfig.config : {}
  const a2a = payload.a2a
  return a2a && typeof a2a === "object" && !Array.isArray(a2a) ? a2a as Record<string, unknown> : undefined
}

function managedA2AArgs(agent: string): string[] {
  const a2a = a2aMachineRuntimeConfig(agent)
  const args = ["--port", String(numberField(a2a, "port", defaultA2APort(agent)))]
  const host = textField(a2a, "host")
  const endpointPath = normalizeA2APath(textField(a2a, "path") || A2A_DEFAULT_PATH)
  const publicUrl = textField(a2a, "publicUrl")
  if (host) args.push("--host", host)
  args.push("--path", endpointPath)
  if (publicUrl) args.push("--base-url", publicUrl)
  return args
}

function compactRuntimeConfigError(agent: string, error: string): string {
  const compact = error.replace(/\s+/g, " ").trim()
  if (/credential vault is locked|vault locked|vault is locked/i.test(compact)) {
    return `vault locked; run 'ouro vault unlock --agent ${agent}' if you have the saved secret, or 'ouro vault replace --agent ${agent}' if none was saved`
  }
  return compact || "unavailable"
}

function runtimeConfigUnavailableDetail(
  agent: string,
  runtimeConfig: RuntimeCredentialConfigReadResult,
): string {
  if (runtimeConfig.ok) return ""
  const itemName = /^vault:[^:]+:(.+)$/.exec(runtimeConfig.itemPath)?.[1] ?? "runtime/config"
  if (runtimeConfig.reason === "missing") return `missing vault ${itemName} (${agent})`
  return `vault ${itemName} unavailable (${compactRuntimeConfigError(agent, runtimeConfig.error)})`
}

function needsMachineRuntimeConfig(agent: string, sense: SenseName): boolean {
  return sense === "bluebubbles" || sense === "voice" || sense === "a2a" || sense === "shepherd" || (sense === "telegram" && productSense(agent, "telegram")?.needsMachineConfig === true)
}

function senseFactsFromRuntimeConfig(
  agent: string,
  senses: AgentSensesConfig,
  runtimeConfig: RuntimeCredentialConfigReadResult,
  machineRuntimeConfig: RuntimeCredentialConfigReadResult = readMachineRuntimeCredentialConfig(agent),
  workbenchHasStaleBundleEntry = false,
): Record<SenseName, SenseConfigFacts> {
  const base: Record<SenseName, SenseConfigFacts> = {
    cli: { configured: true, detail: "local interactive terminal" },
    teams: { configured: false, detail: "not enabled in agent.json" },
    bluebubbles: { configured: false, detail: "not enabled in agent.json" },
    mail: { configured: false, detail: "not enabled in agent.json" },
    voice: { configured: false, detail: "not enabled in agent.json" },
    a2a: { configured: false, detail: "not enabled in agent.json" },
    telegram: { configured: false, detail: "not enabled in agent.json" },
    workbench: { configured: false, detail: "not enabled in agent.json" },
    shepherd: { configured: false, detail: "not enabled in agent.json" },
    "app-sessions": { configured: false, detail: "not enabled in agent.json" },
  }

  const payload = runtimeConfig.ok ? runtimeConfig.config : {}
  const unavailableDetail = runtimeConfigUnavailableDetail(agent, runtimeConfig)
  const teams = payload.teams as Record<string, unknown> | undefined
  const teamsChannel = payload.teamsChannel as Record<string, unknown> | undefined
  const machinePayload = machineRuntimeConfig.ok ? machineRuntimeConfig.config : {}
  const bluebubbles = machinePayload.bluebubbles as Record<string, unknown> | undefined
  const bluebubblesChannel = machinePayload.bluebubblesChannel as Record<string, unknown> | undefined
  const mailroom = payload.mailroom as Record<string, unknown> | undefined
  const integrations = payload.integrations as Record<string, unknown> | undefined
  const voice = machinePayload.voice as Record<string, unknown> | undefined
  const a2a = machinePayload.a2a as Record<string, unknown> | undefined

  const productTelegram = senses.telegram.enabled
    ? productSenseReadiness(agent, "telegram", { runtime: { ok: runtimeConfig.ok, config: payload }, machine: { ok: machineRuntimeConfig.ok, config: machinePayload } })
    : null
  if (productTelegram) {
    base.telegram = productTelegram
  } else if (senses.telegram.enabled) {
    const missing = ["telegramBotToken", "telegramAuthorizedUserId", "telegramAuthorizedChatId"]
      .filter((field) => !textField(payload, field))
    base.telegram = missing.length === 0
      ? { configured: true, detail: "private long poll" }
      : { configured: false, detail: `missing runtime/config: ${missing.join(", ")}` }
  }

  if (senses.teams.enabled) {
    const missing: string[] = []
    if (!textField(teams, "clientId")) missing.push("teams.clientId")
    if (!textField(teams, "clientSecret")) missing.push("teams.clientSecret")
    if (!textField(teams, "tenantId")) missing.push("teams.tenantId")

    base.teams = missing.length === 0
      ? {
          configured: true,
          detail: `:${numberField(teamsChannel, "port", DEFAULT_TEAMS_PORT)}`,
        }
      : {
          configured: false,
          detail: runtimeConfig.ok
              ? `missing ${missing.join("/")}`
              : unavailableDetail,
        }
  }

  if (senses.bluebubbles.enabled) {
    const missing: string[] = []
    if (!textField(bluebubbles, "serverUrl")) missing.push("bluebubbles.serverUrl")
    if (!textField(bluebubbles, "password")) missing.push("bluebubbles.password")

    base.bluebubbles = missing.length === 0
      ? {
          configured: true,
          detail: `:${numberField(bluebubblesChannel, "port", DEFAULT_BLUEBUBBLES_PORT)} ${textField(bluebubblesChannel, "webhookPath") || DEFAULT_BLUEBUBBLES_WEBHOOK_PATH}`,
        }
      : {
          configured: false,
          optional: !machineRuntimeConfig.ok && machineRuntimeConfig.reason === "missing",
          detail: !machineRuntimeConfig.ok && machineRuntimeConfig.reason === "missing"
            ? "not attached on this machine"
            : machineRuntimeConfig.ok
              ? `missing ${missing.join("/")}`
              : runtimeConfigUnavailableDetail(agent, machineRuntimeConfig),
        }
  }
  if (senses.bluebubbles.enabled && base.bluebubbles.configured) {
    // Attached here, but whose Apple ID? Without a declared host, never start.
    const declared = checkBlueBubblesHostDeclared(agent, senses.bluebubbles.hostUsername)
    if (!declared.ok) base.bluebubbles = { configured: false, hostRefused: true, detail: declared.message }
  }

  if (senses.mail.enabled) {
    const privateKeys = mailroom?.privateKeys
    const hasPrivateKeys = !!privateKeys && typeof privateKeys === "object" && !Array.isArray(privateKeys) && Object.values(privateKeys).some((value) => typeof value === "string" && value.trim().length > 0)
    const mailboxAddress = textField(mailroom, "mailboxAddress")
    const missing: string[] = []
    if (!mailboxAddress) missing.push("mailroom.mailboxAddress")
    if (!hasPrivateKeys) missing.push("mailroom.privateKeys")

    base.mail = missing.length === 0
      ? { configured: true, detail: mailboxAddress }
      : {
          configured: false,
          detail: runtimeConfig.ok
            ? `missing ${missing.join("/")}`
            : unavailableDetail,
        }
  }

  if (senses.voice.enabled) {
    const portableVoice = payload.voice as Record<string, unknown> | undefined
    const conversationEngine = (
      textField(voice, "twilioConversationEngine")
      || textField(voice, "conversationEngine")
      || textField(portableVoice, "twilioConversationEngine")
      || textField(portableVoice, "conversationEngine")
      || "cascade"
    ).toLowerCase()
    const twilioTransportMode = (textField(voice, "twilioTransportMode") || "record-play").toLowerCase()
    const twilioPublicUrl = textField(voice, "twilioPublicUrl")
    const hasOpenAIRealtimeKey = !!(
      textField(portableVoice, "openaiRealtimeApiKey")
      || textField(integrations, "openaiApiKey")
      || textField(integrations, "openaiEmbeddingsApiKey")
    )
    const missing: string[] = []
    /* v8 ignore start -- voice setup missing-field matrix is enforced by the voice runtime resolver; sense-manager only renders human-readable readiness facts @preserve */
    if (conversationEngine === "openai-realtime" || conversationEngine === "openai-sip") {
      if (conversationEngine === "openai-realtime" && twilioTransportMode !== "media-stream") {
        missing.push("voice.twilioTransportMode=media-stream")
      }
      if (!hasOpenAIRealtimeKey) {
        missing.push("voice.openaiRealtimeApiKey")
      }
      if (conversationEngine === "openai-sip") {
        if (!textField(portableVoice, "openaiSipProjectId") && !textField(voice, "openaiSipProjectId")) {
          missing.push("voice.openaiSipProjectId")
        }
        const allowUnsignedWebhooks = booleanField(portableVoice, "openaiSipAllowUnsignedWebhooks")
          || booleanField(voice, "openaiSipAllowUnsignedWebhooks")
        if (!allowUnsignedWebhooks && !textField(portableVoice, "openaiSipWebhookSecret") && !textField(voice, "openaiSipWebhookSecret")) {
          missing.push("voice.openaiSipWebhookSecret")
        }
      }
    } else {
      if (!textField(integrations, "elevenLabsApiKey")) missing.push("integrations.elevenLabsApiKey")
      if (!textField(integrations, "elevenLabsVoiceId") && !textField(portableVoice, "elevenLabsVoiceId")) {
        missing.push("integrations.elevenLabsVoiceId")
      }
      if (!textField(voice, "whisperCliPath")) missing.push("voice.whisperCliPath")
      if (!textField(voice, "whisperModelPath")) missing.push("voice.whisperModelPath")
    }
    /* v8 ignore stop */

    base.voice = missing.length === 0
      ? {
          configured: true,
          /* v8 ignore start -- voice detail copy mirrors runtime resolver modes; resolver tests own the matrix @preserve */
          detail: conversationEngine === "openai-sip"
            ? twilioPublicUrl
              ? "OpenAI Realtime SIP speech-to-speech; Twilio phone transport attached"
              : "OpenAI Realtime SIP speech-to-speech"
            : conversationEngine === "openai-realtime"
            ? twilioPublicUrl
              ? "OpenAI Realtime speech-to-speech; Twilio phone transport attached"
              : "OpenAI Realtime speech-to-speech"
            : twilioPublicUrl
            ? "local Whisper.cpp STT + ElevenLabs TTS; Twilio phone transport attached"
            : "local Whisper.cpp STT + ElevenLabs TTS",
          /* v8 ignore stop */
        }
      : {
          configured: false,
          optional: !machineRuntimeConfig.ok && machineRuntimeConfig.reason === "missing",
          detail: !machineRuntimeConfig.ok && machineRuntimeConfig.reason === "missing"
            ? "not attached on this machine"
            : runtimeConfig.ok && machineRuntimeConfig.ok
              ? `missing ${missing.join("/")}`
              : !runtimeConfig.ok
                ? unavailableDetail
                : runtimeConfigUnavailableDetail(agent, machineRuntimeConfig),
        }
  }

  if (senses.a2a.enabled) {
    const port = numberField(a2a, "port", defaultA2APort(agent))
    const endpointPath = normalizeA2APath(textField(a2a, "path") || A2A_DEFAULT_PATH)
    const publicUrl = textField(a2a, "publicUrl")
    base.a2a = {
      configured: true,
      /* v8 ignore next -- listSenseRows tests cover the public URL; daemon defaults cover the local port in live startup smoke @preserve */
      detail: publicUrl ? `${publicUrl}${endpointPath}` : `:${port} ${endpointPath}`,
    }
  }

  if (senses.shepherd.enabled) {
    base.shepherd = !machineRuntimeConfig.ok && machineRuntimeConfig.reason !== "missing"
      ? { configured: false, detail: runtimeConfigUnavailableDetail(agent, machineRuntimeConfig) }
      : shepherdConfigFacts(machinePayload)
  }

  if (senses["app-sessions"].enabled) {
    base["app-sessions"] = { configured: true, detail: "this machine's GitHub Copilot app" }
  }

  if (workbenchHasStaleBundleEntry || senses.workbench.enabled) {
    base.workbench = {
      configured: false,
      detail: WORKBENCH_STALE_BUNDLE_DETAIL,
    }
  }

  return base
}

function senseRepairHint(agent: string, sense: SenseName): string {
  if (sense === "teams") {
    return `Run 'ouro vault config set --agent ${agent} --key teams.clientId', teams.clientSecret, and teams.tenantId; then run 'ouro up' again.`
  }
  if (sense === "mail") {
    return `Agent-runnable: provision Mailroom access with 'ouro connect mail --agent ${agent}', then restart with 'ouro up'.`
  }
  if (sense === "voice") {
    return `Agent-runnable: run 'ouro connect voice --agent ${agent}' for config guidance; use voice.twilioConversationEngine=openai-sip with voice.openaiRealtimeApiKey, voice.openaiSipProjectId, and voice.openaiSipWebhookSecret for preferred SIP phone voice; use openai-realtime for Media Streams fallback, or save ElevenLabs and local Whisper.cpp settings for cascade fallback; then run 'ouro up' again.`
  }
  /* v8 ignore next -- A2A currently has no credential-gated not-configured state; kept for future repair copy symmetry @preserve */
  if (sense === "a2a") {
    return `Agent-runnable: run 'ouro connect a2a --agent ${agent}', then restart with 'ouro up'.`
  }
  if (sense === "telegram") {
    return productSenseRepairHint(agent, "telegram")
      ?? `Agent-runnable: store Telegram bot/user/chat coordinates with 'ouro connect telegram --agent ${agent}', then restart with 'ouro up'.`
  }
  if (sense === "shepherd") return shepherdRepairHint(agent)
  /* v8 ignore next -- Workbench is deliberately not daemon-managed, so getSenseInventory never asks the daemon manager for a repair hint @preserve */
  if (sense === "workbench") {
    return `Agent-runnable: install Ouro Workbench.app, then launch the boss through Workbench or run 'ouro acp-serve --agent ${agent} --workbench-mcp'; 'ouro connect workbench --agent ${agent}' only cleans stale bundle entries.`
  }
  return `Run 'ouro connect bluebubbles --agent ${agent}' to attach BlueBubbles on this machine; then run 'ouro up' again.`
}

function currentMachineId(): string {
  return loadOrCreateMachineIdentity({ homeDir: os.homedir() }).machineId
}

function parseSenseSnapshotName(name: string): { agent: string; sense: SenseName } | null {
  const parts = name.split(":")
  if (parts.length !== 2) return null
  const [agent, sense] = parts
  if (sense !== "teams" && sense !== "bluebubbles" && sense !== "mail" && sense !== "voice" && sense !== "a2a" && sense !== "telegram" && sense !== "shepherd" && sense !== "app-sessions") return null
  return { agent, sense }
}

function runtimeInfoFor(status: string): SenseRuntimeInfo {
  if (status === "running") return { runtime: "running" }
  return { runtime: "error" }
}

function managedSenseEntry(sense: Exclude<SenseName, "cli" | "workbench">): string {
  if (sense === "teams") return "senses/teams-entry.js"
  if (sense === "bluebubbles") return "senses/bluebubbles/entry.js"
  if (sense === "voice") return "senses/voice-entry.js"
  if (sense === "a2a") return "senses/a2a-entry.js"
  if (sense === "telegram") return "senses/telegram-entry.js"
  if (sense === "shepherd") return "senses/shepherd-entry.js"
  if (sense === "app-sessions") return "senses/app-sessions-entry.js"
  return "senses/mail-entry.js"
}

function runtimeCredentialBootstrapFor(agent: string): {
  agentName: string
  runtimeConfig?: RuntimeCredentialConfig
  machineRuntimeConfig?: RuntimeCredentialConfig
  machineId?: string
  providerCredentialRecords?: ProviderCredentialRecord[]
  absent?: RuntimeCredentialItemKind[]
} | null {
  const runtime = readRuntimeCredentialConfig(agent)
  // Every sense can run chat-turn tools against this machine's attachments.
  const machineId = currentMachineId()
  const machine = readMachineRuntimeCredentialConfig(agent)
  const providerPool = readProviderCredentialPool(agent)
  const providerCredentialRecords = providerPool.ok
    ? Object.values(providerPool.pool.providers).filter((record): record is ProviderCredentialRecord => !!record)
    : []
  const absent = confirmedAbsentRuntimeCredentialItems(agent)
  const bootstrap = {
    agentName: agent,
    runtimeConfig: runtime.ok ? runtime.config : undefined,
    machineRuntimeConfig: machine.ok ? machine.config : undefined,
    machineId,
    providerCredentialRecords: providerCredentialRecords.length > 0 ? providerCredentialRecords : undefined,
    absent: absent.length > 0 ? absent : undefined,
  }
  if (!bootstrap.runtimeConfig && !bootstrap.machineRuntimeConfig && !bootstrap.providerCredentialRecords && !bootstrap.absent) return null
  return bootstrap
}

function blueBubblesRuntimeStateIsFresh(lastCheckedAt?: string, now = Date.now()): boolean {
  if (!lastCheckedAt) {
    return false
  }

  const checkedAt = Date.parse(lastCheckedAt)
  if (!Number.isFinite(checkedAt)) {
    return false
  }

  return checkedAt >= now - BLUEBUBBLES_RUNTIME_FRESHNESS_WINDOW_MS
}

// Minimal BlueBubbles runtime state shape — read directly from JSON to avoid
// importing from senses/ (heart must not depend on senses).
interface BlueBubblesRuntimeStateSlice {
  upstreamStatus: "unknown" | "ok" | "error"
  detail: string
  lastCheckedAt?: string
  /** Written on every listener write and on sync ticks a running pass skips. */
  lastHeartbeatAt?: string
  proofMethod?: string
  pendingRecoveryCount: number
  failedRecoveryCount: number
  /** The file was there but could not be parsed; it may be mid-write. */
  unreadable?: boolean
  oldestPendingRecoveryAt?: string
  oldestPendingRecoveryAgeMs?: number
  activeTurnCount?: number
  stalledTurnCount?: number
  oldestActiveTurnStartedAt?: string
  oldestActiveTurnAgeMs?: number
}

function readBlueBubblesRuntimeJson(runtimePath: string): BlueBubblesRuntimeStateSlice {
  try {
    const raw = fs.readFileSync(runtimePath, "utf-8")
    const parsed = JSON.parse(raw) as Partial<BlueBubblesRuntimeStateSlice>
    /* v8 ignore start -- branches: ternary fallbacks for missing/malformed BB runtime fields @preserve */
    return {
      upstreamStatus: parsed.upstreamStatus === "ok" || parsed.upstreamStatus === "error"
        ? parsed.upstreamStatus
        : "unknown",
      detail: typeof parsed.detail === "string" && parsed.detail.trim()
        ? parsed.detail
        : "startup health probe pending",
      lastCheckedAt: typeof parsed.lastCheckedAt === "string" ? parsed.lastCheckedAt : undefined,
      lastHeartbeatAt: typeof parsed.lastHeartbeatAt === "string" ? parsed.lastHeartbeatAt : undefined,
      proofMethod: typeof parsed.proofMethod === "string" && parsed.proofMethod.trim()
        ? parsed.proofMethod
        : undefined,
      pendingRecoveryCount: typeof parsed.pendingRecoveryCount === "number" && Number.isFinite(parsed.pendingRecoveryCount)
        ? parsed.pendingRecoveryCount
        : 0,
      failedRecoveryCount: typeof parsed.failedRecoveryCount === "number" && Number.isFinite(parsed.failedRecoveryCount)
        ? parsed.failedRecoveryCount
        : 0,
      oldestPendingRecoveryAt: typeof parsed.oldestPendingRecoveryAt === "string" ? parsed.oldestPendingRecoveryAt : undefined,
      oldestPendingRecoveryAgeMs: typeof parsed.oldestPendingRecoveryAgeMs === "number" && Number.isFinite(parsed.oldestPendingRecoveryAgeMs)
        ? parsed.oldestPendingRecoveryAgeMs
        : undefined,
      activeTurnCount: typeof parsed.activeTurnCount === "number" && Number.isFinite(parsed.activeTurnCount)
        ? parsed.activeTurnCount
        : undefined,
      stalledTurnCount: typeof parsed.stalledTurnCount === "number" && Number.isFinite(parsed.stalledTurnCount)
        ? parsed.stalledTurnCount
        : undefined,
      oldestActiveTurnStartedAt: typeof parsed.oldestActiveTurnStartedAt === "string" ? parsed.oldestActiveTurnStartedAt : undefined,
      oldestActiveTurnAgeMs: typeof parsed.oldestActiveTurnAgeMs === "number" && Number.isFinite(parsed.oldestActiveTurnAgeMs)
        ? parsed.oldestActiveTurnAgeMs
        : undefined,
    }
    /* v8 ignore stop */
  /* v8 ignore start -- defensive: catch for missing/corrupt BB runtime state file @preserve */
  } catch {
    return { upstreamStatus: "unknown", detail: "startup health probe pending", pendingRecoveryCount: 0, failedRecoveryCount: 0, unreadable: true }
  }
  /* v8 ignore stop */
}

/** A send's record that BlueBubbles cannot send (senses/bluebubbles/send-health.ts writes it); null when sends work or nothing is recorded. */
function readBlueBubblesSendBlock(runtimeDir: string): { detail: string } | null {
  try {
    const parsed = JSON.parse(fs.readFileSync(path.join(runtimeDir, "send-health.json"), "utf-8")) as { status?: unknown; detail?: unknown; since?: unknown }
    if (parsed.status !== "blocked") return null
    const detail = typeof parsed.detail === "string" && parsed.detail.trim() ? parsed.detail : "BlueBubbles sends are failing"
    return { detail: typeof parsed.since === "string" ? `${detail} (failing since ${parsed.since})` : detail }
  } catch {
    return null
  }
}

/** The listener's latest sign of life: its last health check, or a sync heartbeat written since. */
function blueBubblesLatestProof(state: BlueBubblesRuntimeStateSlice): { at?: string; method?: string } {
  const checkedMs = state.lastCheckedAt ? Date.parse(state.lastCheckedAt) : Number.NaN
  const heartbeatMs = state.lastHeartbeatAt ? Date.parse(state.lastHeartbeatAt) : Number.NaN
  if (!Number.isFinite(heartbeatMs) || checkedMs >= heartbeatMs) return { at: state.lastCheckedAt, method: state.proofMethod }
  // Every write stamps a heartbeat a moment after its check, so the heartbeat is named the proof only once the check is old.
  return { at: state.lastHeartbeatAt, method: blueBubblesRuntimeStateIsFresh(state.lastCheckedAt) ? state.proofMethod : "bluebubbles.syncHeartbeat" }
}

function readBlueBubblesRuntimeFacts(
  agent: string,
  bundlesRoot: string,
  snapshot?: SenseRuntimeInfo,
): SenseRuntimeFacts {
  const agentRoot = path.join(bundlesRoot, `${agent}.ouro`)
  const runtimePath = path.join(agentRoot, "state", "senses", "bluebubbles", "runtime.json")
  if (!fs.existsSync(runtimePath)) {
    return { runtime: snapshot?.runtime }
  }

  const state = readBlueBubblesRuntimeJson(runtimePath)
  const proof = blueBubblesLatestProof(state)
  const proofAtMs = proof.at ? Date.parse(proof.at) : Number.NaN
  const proofFacts = {
    proofMethod: proof.method ?? "bluebubbles.checkHealth",
    lastProofAt: proof.at,
    proofAgeMs: Number.isFinite(proofAtMs) ? Math.max(0, Date.now() - proofAtMs) : undefined,
    pendingRecoveryCount: state.pendingRecoveryCount,
    failedRecoveryCount: state.failedRecoveryCount,
    oldestPendingRecoveryAt: state.oldestPendingRecoveryAt,
    oldestPendingRecoveryAgeMs: state.oldestPendingRecoveryAgeMs,
    activeTurnCount: state.activeTurnCount,
    stalledTurnCount: state.stalledTurnCount,
    oldestActiveTurnStartedAt: state.oldestActiveTurnStartedAt,
    oldestActiveTurnAgeMs: state.oldestActiveTurnAgeMs,
  }
  if (!blueBubblesRuntimeStateIsFresh(proof.at)) {
    // A running listener that has stopped proving itself is not healthy, whatever its process state says.
    if (proof.at && snapshot?.runtime === "running") {
      return {
        runtime: "error",
        ...proofFacts,
        lastFailure: "BlueBubbles proof is stale",
        failureLayer: "proof_freshness",
        recoveryAction: `the daemon restarts the BlueBubbles listener once its proof has not changed for ${Math.round(BLUEBUBBLES_STALE_PROOF_RESTART_MS / 60_000)}m`,
      }
    }
    return {
      runtime: snapshot?.runtime,
      lastFailure: proof.at ? "BlueBubbles proof is stale" : undefined,
      failureLayer: proof.at ? "proof_freshness" : undefined,
    }
  }

  if (snapshot?.runtime !== "running") {
    return {
      runtime: "error",
      detail: "BlueBubbles listener is not running",
      ...proofFacts,
      lastFailure: "listener process is not running",
      failureLayer: "listener",
      recoveryAction: "daemon process manager will restart the BlueBubbles listener after an unsolicited exit",
    }
  }

  if (state.upstreamStatus === "error") {
    return {
      runtime: "error",
      detail: state.detail,
      ...proofFacts,
      lastFailure: state.detail,
      failureLayer: "upstream",
      recoveryAction: "verify BlueBubbles server/app auth and local machine attachment, then retry the listener",
    }
  }

  // The health check proves BlueBubbles answers, not that it can send: a send that macOS refused says more.
  const sendBlock = readBlueBubblesSendBlock(path.dirname(runtimePath))
  if (sendBlock) {
    return {
      runtime: "error",
      detail: sendBlock.detail,
      ...proofFacts,
      lastFailure: sendBlock.detail,
      failureLayer: "send",
      recoveryAction: "fix what the detail names on the BlueBubbles host; sends are still tried, and the next one that goes through clears this",
    }
  }

  if (state.pendingRecoveryCount > 0) {
    return {
      runtime: "error",
      detail: state.detail,
      ...proofFacts,
      lastFailure: state.detail,
      failureLayer: "recovery_queue",
      recoveryAction: "queued recovery will retry; inspect BlueBubbles inbound/recovery sidecar logs if age keeps growing",
    }
  }

  if ((state.stalledTurnCount ?? 0) > 0) {
    return {
      runtime: "error",
      detail: state.detail,
      ...proofFacts,
      lastFailure: state.detail,
      failureLayer: "live_turn_stall",
      recoveryAction: "live iMessage turn timeout/watchdog will release the lane and recovery will retry captured messages",
    }
  }

  if (state.upstreamStatus === "ok") {
    return {
      runtime: "running",
      ...proofFacts,
      ...(state.failedRecoveryCount > 0 ? { detail: state.detail } : {}),
      ...(state.failedRecoveryCount > 0 ? {
        lastFailure: state.detail,
        failureLayer: "recovery_quarantine",
        recoveryAction: "inspect quarantined BlueBubbles recovery failures; live transport remains reachable",
      } : {}),
    }
  }

  return { runtime: snapshot?.runtime, ...proofFacts }
}

/** The row's turn facts for a sense watched by `senses/turn-watch.ts`, and the failure when a turn has stalled. */
function turnWatchFields(watched: { snapshot: TurnsInFlightSnapshot; workerPid?: number } | undefined): Partial<DaemonSenseRow> {
  if (!watched) return {}
  const turns = watched.snapshot
  const facts = {
    activeTurnCount: turns.activeTurnCount,
    stalledTurnCount: turns.stalledTurnCount,
    oldestActiveTurnStartedAt: turns.oldestActiveTurnStartedAt,
    oldestActiveTurnAgeMs: turns.oldestActiveTurnAgeMs,
  }
  if (turns.stalledTurnCount === 0) return facts
  const count = turns.stalledTurnCount
  const detail = `${count} ${count === 1 ? "turn has" : "turns have"} recorded no progress for ${Math.floor(Number(turns.longestSilenceMs) / 60_000)}m`
  return {
    ...facts,
    detail,
    lastFailure: detail,
    failureLayer: "live_turn_stall",
    recoveryAction: `look in the sense's log for the turn's last step; ${stalledTurnRemedy(turns.stalledPids as number[], watched.workerPid)}`,
  }
}

/**
 * How the stalled turns end. A turn can run outside the sense's worker (a daemon ask, a foreground serve), where
 * restarting the sense won't end it; when the worker's pid is unknown, that can't be told.
 */
function stalledTurnRemedy(stalledPids: number[], workerPid: number | undefined): string {
  if (workerPid === undefined) {
    return `the turn runs in process ${stalledPids.join(", ")}; if that is the sense's worker, restarting the sense ends it`
  }
  const others = stalledPids.filter((pid) => pid !== workerPid)
  if (others.length === 0) return "restarting the sense ends the turn"
  const outside = `the turn in process ${others.join(", ")} runs outside the sense's worker and ends only with that process`
  return others.length < stalledPids.length ? `restarting the sense ends the worker's turn; ${outside}` : outside
}

export class DaemonSenseManager implements DaemonSenseManagerLike {
  private readonly processManager: NonNullable<DaemonSenseManagerOptions["processManager"]>
  private readonly contexts: Map<string, AgentSenseContext>
  private readonly pendingConfigRefreshes = new Set<string>()
  private readonly configRefreshRetryTimers = new Map<string, ReturnType<typeof setTimeout>>()
  private readonly configRefreshRetryAttempts = new Map<string, number>()
  private readonly bundlesRoot: string
  private readonly quiescedShepherdOwners = new Set<string>()
  private readonly initiallyUnmanagedShepherdOwners: Set<string>
  private readonly presenceOwner: (agent: string, sense: string) => { owns: boolean; owner: string | null; ownerName?: string; waiting?: boolean } | null
  private readonly presenceFlagOn: () => boolean
  /** Shared senses skipped because another machine owns them; started here when ownership arrives. */
  private readonly notOwnerSkipped = new Set<string>()
  private readonly monotonicNow: () => number
  /** Per agent: the listener process and proof last seen, since when (monotonic), and restarts that brought no new proof. */
  private readonly blueBubblesProofWatch = new Map<string, { process: string; proofAt: string | null; sinceMs: number; restarts: number }>()

  constructor(options: DaemonSenseManagerOptions) {
    const bundlesRoot = options.bundlesRoot ?? path.join(os.homedir(), "AgentBundles")
    this.bundlesRoot = bundlesRoot
    /* v8 ignore next -- production default; tests inject the clock @preserve */
    this.monotonicNow = options.monotonicNow ?? (() => performance.now())
    /* v8 ignore start -- production default reads the real roster and machine identity; tests inject presenceOwner @preserve */
    this.presenceOwner = options.presenceOwner ?? ((agent, sense) => {
      if (!isSharedSense(sense)) return null
      const presence = readPresenceForAgent(path.join(bundlesRoot, `${agent}.ouro`))
      if (!presence) return null
      const machineId = currentMachineId()
      const owner = effectiveOwner(presence, sense)
      const owns = mayRunSense(presence, machineId, sense)
      return { owns, owner, ownerName: findRosterMachine(presence, owner)?.name ?? owner, waiting: !owns && owner === machineId }
    })
    this.presenceFlagOn = options.presenceFlagOn ?? (() => readLocalPresenceSettings().enabled)
    /* v8 ignore stop */
    this.contexts = new Map(
      options.agents.map((agent) => {
        const { senses, workbenchHasStaleBundleEntry } = readAgentSenses(path.join(bundlesRoot, `${agent}.ouro`, "agent.json"))
        const facts = senseFactsFromRuntimeConfig(
          agent,
          senses,
          readRuntimeCredentialConfig(agent),
          readMachineRuntimeCredentialConfig(agent),
          workbenchHasStaleBundleEntry,
        )
        return [agent, { senses, workbenchHasStaleBundleEntry, facts }]
      }),
    )

    this.initiallyUnmanagedShepherdOwners = new Set([...this.contexts.entries()].filter(([, context]) => !context.senses.shepherd.enabled).map(([agent]) => agent))
    const managedSenseAgents = [...this.contexts.entries()].flatMap(([agent, context]) => {
      return (["teams", "bluebubbles", "mail", "voice", "a2a", "telegram", "shepherd", "app-sessions"] as Exclude<SenseName, "cli" | "workbench">[])
        .filter((sense) => context.senses[sense].enabled)
        .map((sense) => ({
          name: `${agent}:${sense}`,
          agentArg: agent,
          entry: managedSenseEntry(sense),
          channel: sense,
          autoStart: true,
          ...(sense === "a2a" ? { args: managedA2AArgs(agent), getArgs: () => managedA2AArgs(agent) } : {}),
          getRuntimeCredentialBootstrap: () => runtimeCredentialBootstrapFor(agent),
        }))
    })

    this.processManager = options.processManager ?? new DaemonProcessManager({
      agents: managedSenseAgents,
      ...(options.workerMaxOldSpaceMb !== undefined ? { workerMaxOldSpaceMb: options.workerMaxOldSpaceMb } : {}),
      configCheck: async (name) => {
        const parsed = parseSenseSnapshotName(name)
        if (!parsed) return { ok: true }
        if (parsed.sense === "shepherd" && this.quiescedShepherdOwners.has(parsed.agent)) return { ok: false, skip: true, error: "Shepherd is quiesced for maintenance until daemon restart" }
        const ownership = this.presenceOwner(parsed.agent, parsed.sense)
        if (ownership && !ownership.owns) {
          this.notOwnerSkipped.add(name)
          return { ok: false, skip: true, error: `${parsed.sense}: not owner; ${parsed.agent}'s presence roster gives it to ${ownership.owner ?? "another machine"}` }
        }
        this.notOwnerSkipped.delete(name)
        const context = this.contexts.get(parsed.agent)
        if (!context) return { ok: true }
        context.facts = senseFactsFromRuntimeConfig(
          parsed.agent,
          context.senses,
          readRuntimeCredentialConfig(parsed.agent),
          readMachineRuntimeCredentialConfig(parsed.agent),
          context.workbenchHasStaleBundleEntry,
        )
        const fact = context.facts[parsed.sense]
        if (fact.configured) return { ok: true }
        this.scheduleSenseConfigRefresh(name, parsed)
        if (fact.optional) {
          return {
            ok: false,
            skip: true,
            error: `${parsed.sense} is enabled for ${parsed.agent} but not attached on this machine`,
          }
        }
        return {
          ok: false,
          skip: true,
          error: `${parsed.sense} is enabled for ${parsed.agent} but runtime credentials are not ready: ${fact.detail}`,
          fix: senseRepairHint(parsed.agent, parsed.sense),
        }
      },
    })

    emitNervesEvent({
      component: "channels",
      event: "channel.daemon_sense_manager_init",
      message: "initialized daemon sense manager",
      meta: {
        agents: options.agents,
        managedSenseProcesses: managedSenseAgents.map((entry) => entry.name),
      },
    })
  }

  private scheduleSenseConfigRefresh(name: string, parsed: { agent: string; sense: SenseName }, delayMs = 0): void {
    if (this.pendingConfigRefreshes.has(name) || this.configRefreshRetryTimers.has(name)) return
    if (delayMs > 0) {
      const timer = setTimeout(() => {
        this.configRefreshRetryTimers.delete(name)
        this.pendingConfigRefreshes.add(name)
        void this.refreshSenseConfigAndRetry(name, parsed)
      }, delayMs)
      this.configRefreshRetryTimers.set(name, timer)
      emitNervesEvent({
        level: "warn",
        component: "channels",
        event: "channel.daemon_sense_config_retry_scheduled",
        message: "scheduled managed sense config retry",
        meta: {
          agent: parsed.agent,
          sense: parsed.sense,
          managedName: name,
          delayMs,
          attempt: this.configRefreshRetryAttempts.get(name)!,
        },
      })
      return
    }
    this.pendingConfigRefreshes.add(name)
    void this.refreshSenseConfigAndRetry(name, parsed)
  }

  private nextConfigRetryDelayMs(name: string): number {
    const attempt = (this.configRefreshRetryAttempts.get(name) ?? 0) + 1
    this.configRefreshRetryAttempts.set(name, attempt)
    return SENSE_CONFIG_RETRY_DELAYS_MS[Math.min(attempt - 1, SENSE_CONFIG_RETRY_DELAYS_MS.length - 1)]
  }

  private clearConfigRetryState(name: string): void {
    clearTimeout(this.configRefreshRetryTimers.get(name))
    this.configRefreshRetryTimers.delete(name)
    this.configRefreshRetryAttempts.delete(name)
  }

  private shouldRetryConfigRefresh(
    agent: string,
    sense: SenseName,
    runtimeConfig: RuntimeCredentialConfigReadResult,
    machineRuntimeConfig: RuntimeCredentialConfigReadResult,
  ): boolean {
    if (!runtimeConfig.ok && runtimeConfig.reason === "unavailable") return true
    if (
      needsMachineRuntimeConfig(agent, sense) &&
      !machineRuntimeConfig.ok &&
      machineRuntimeConfig.reason === "unavailable"
    ) return true
    return false
  }

  private async refreshSenseConfigAndRetry(name: string, parsed: { agent: string; sense: SenseName }): Promise<void> {
    let retryAfterMs: number | null = null
    try {
      const refreshed = await refreshRuntimeCredentialConfig(parsed.agent, { preserveCachedOnFailure: true })
      const machineRefreshed = needsMachineRuntimeConfig(parsed.agent, parsed.sense)
        ? await refreshMachineRuntimeCredentialConfig(parsed.agent, currentMachineId(), { preserveCachedOnFailure: true })
        : readMachineRuntimeCredentialConfig(parsed.agent)
      const context = this.contexts.get(parsed.agent)
      /* v8 ignore next -- defensive: config refreshes are only scheduled for known agent contexts @preserve */
      if (!context) return
      if (parsed.sense === "shepherd" && this.quiescedShepherdOwners.has(parsed.agent)) return
      context.facts = senseFactsFromRuntimeConfig(parsed.agent, context.senses, refreshed, machineRefreshed, context.workbenchHasStaleBundleEntry)
      if (!context.facts[parsed.sense].configured) {
        if (this.shouldRetryConfigRefresh(parsed.agent, parsed.sense, refreshed, machineRefreshed)) {
          retryAfterMs = this.nextConfigRetryDelayMs(name)
        } else {
          this.clearConfigRetryState(name)
        }
        return
      }
      this.clearConfigRetryState(name)
      setTimeout(() => {
        if (parsed.sense === "shepherd" && this.quiescedShepherdOwners.has(parsed.agent)) return
        void this.processManager.startAgent?.(name).catch((error) => {
          emitNervesEvent({
            level: "error",
            component: "channels",
            event: "channel.daemon_sense_autostart_error",
            message: "sense autostart failed",
            /* v8 ignore next -- defensive: process manager rejects with Error instances in normal use @preserve */
            meta: { error: error instanceof Error ? error.message : String(error) },
          })
        })
      }, 0)
    } catch (error) {
      emitNervesEvent({
        level: "error",
        component: "channels",
        event: "channel.daemon_sense_autostart_error",
        message: "sense config refresh failed",
        /* v8 ignore next -- defensive: runtime credential refresh rejects with Error instances in normal use @preserve */
        meta: { error: error instanceof Error ? error.message : String(error) },
      })
    } finally {
      this.pendingConfigRefreshes.delete(name)
      if (retryAfterMs !== null) {
        this.scheduleSenseConfigRefresh(name, parsed, retryAfterMs)
      }
    }
  }

  private async refreshEnabledSenseConfigs(): Promise<void> {
    const refreshes = [...this.contexts.entries()].map(async ([agent, context]) => {
      const enabledManagedSenses = (["teams", "bluebubbles", "mail", "voice", "a2a", "telegram", "shepherd", "app-sessions"] as Exclude<SenseName, "cli" | "workbench">[])
        .filter((sense) => context.senses[sense].enabled)
      /* v8 ignore next -- periodic refresh work only exists when a managed background sense is enabled @preserve */
      if (enabledManagedSenses.length === 0) return

      const runtimeConfig = await refreshRuntimeCredentialConfig(agent, { preserveCachedOnFailure: true })
      const needsMachineConfig = enabledManagedSenses.some((sense) => needsMachineRuntimeConfig(agent, sense))
      const machineRuntimeConfig = needsMachineConfig
        ? await refreshMachineRuntimeCredentialConfig(agent, currentMachineId(), { preserveCachedOnFailure: true })
        : readMachineRuntimeCredentialConfig(agent)

      context.facts = senseFactsFromRuntimeConfig(agent, context.senses, runtimeConfig, machineRuntimeConfig, context.workbenchHasStaleBundleEntry)
    })

    await Promise.all(refreshes)
  }

  /**
   * Follow the presence roster: stop a shared sense another machine now owns,
   * and start one this machine now owns. The daemon runs this every minute,
   * so a handoff takes effect once each machine has pulled it.
   */
  async reconcilePresence(): Promise<void> {
    const snapshots = this.processManager.listAgentSnapshots()
    for (const [agent, context] of this.contexts.entries()) {
      for (const sense of ["teams", "bluebubbles", "mail", "voice", "a2a", "telegram"] as const) {
        if (!context.senses[sense].enabled) continue
        const ownership = this.presenceOwner(agent, sense)
        const name = `${agent}:${sense}`
        if (!ownership) {
          // The roster is gone: back to the home lease, so run what was held. A flag turned off here keeps
          // holding until the daemon restarts, which publishes that this machine left before any sense starts.
          if (this.presenceFlagOn() && this.notOwnerSkipped.delete(name)) await this.processManager.startAgent?.(name)
          continue
        }
        const snapshot = snapshots.find((row) => row.name === name)
        const running = !!snapshot && (snapshot.pid ?? null) !== null
        if (!ownership.owns && running) {
          emitOwnershipChange(agent, sense, false, ownership.owner)
          this.notOwnerSkipped.add(name)
          await this.processManager.stopAgent?.(name)
        } else if (ownership.owns && !running && this.notOwnerSkipped.has(name)) {
          emitOwnershipChange(agent, sense, true, ownership.owner)
          this.notOwnerSkipped.delete(name)
          await this.processManager.startAgent?.(name)
        }
      }
    }
  }

  async startAutoStartSenses(): Promise<void> {
    await this.refreshEnabledSenseConfigs()
    await this.processManager.startAutoStartAgents()
  }

  triggerAutoStartSenses(): void {
    void this.refreshEnabledSenseConfigs()
      .catch((error) => {
        emitNervesEvent({
          level: "error",
          component: "channels",
          event: "channel.daemon_sense_autostart_error",
          message: "sense config refresh failed",
          meta: { error: error instanceof Error ? error.message : /* v8 ignore next -- defensive non-Error refresh rejection @preserve */ String(error) },
        })
      })
      .then(() => {
        if (this.processManager.triggerAutoStartAgents) {
          this.processManager.triggerAutoStartAgents()
          return
        }
        void this.processManager.startAutoStartAgents().catch((error) => {
          emitNervesEvent({
            level: "error",
            component: "channels",
            event: "channel.daemon_sense_autostart_error",
            message: "sense autostart failed",
            meta: { error: error instanceof Error ? error.message : String(error) },
          })
        })
      })
  }

  async stopAll(): Promise<void> {
    for (const timer of this.configRefreshRetryTimers.values()) {
      clearTimeout(timer)
    }
    this.configRefreshRetryTimers.clear()
    this.configRefreshRetryAttempts.clear()
    await this.processManager.stopAll()
  }

  /* v8 ignore start -- pid collection for orphan cleanup pidfile @preserve */
  listManagedPids(): number[] {
    return this.processManager.listAgentSnapshots()
      .map((s) => s.pid)
      .filter((pid): pid is number => pid !== null && pid !== undefined)
  }
  /* v8 ignore stop */

  private assertShepherdDisabled(agent: string): void {
    if (!/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(agent) || !this.contexts.has(agent)) throw new Error("unknown Shepherd owner")
    const config: unknown = JSON.parse(fs.readFileSync(path.join(this.bundlesRoot, `${agent}.ouro`, "agent.json"), "utf8"))
    const object = (value: unknown): value is Record<string, unknown> => value !== null && typeof value === "object" && !Array.isArray(value)
    if (!object(config) || !object(config.senses) || !object(config.senses.shepherd) || config.senses.shepherd.enabled !== false) {
      throw new Error("maintenance requires explicitly disabled Shepherd in fresh agent.json")
    }
  }

  async quiesceShepherd(agent: string): Promise<ShepherdSenseStoppedProof> {
    this.assertShepherdDisabled(agent)
    this.quiescedShepherdOwners.add(agent)
    this.contexts.get(agent)!.senses.shepherd.enabled = false
    const managedName = `${agent}:shepherd`
    const snapshot = this.processManager.listAgentSnapshots().find(row => row.name === managedName)
    if (snapshot && (snapshot.status !== "stopped" || snapshot.pid !== null)) {
      if (!this.processManager.stopAgent) throw new Error("managed Shepherd stop is unavailable")
      const retry = this.configRefreshRetryTimers.get(managedName)
      if (retry) clearTimeout(retry)
      this.configRefreshRetryTimers.delete(managedName)
      this.configRefreshRetryAttempts.delete(managedName)
      await this.processManager.stopAgent(managedName)
    }
    return this.shepherdStoppedProof(agent)
  }

  shepherdStoppedProof(agent: string): ShepherdSenseStoppedProof {
    this.assertShepherdDisabled(agent)
    const snapshots = this.processManager.listAgentSnapshots().filter(row => row.name === `${agent}:shepherd`)
    // Disabled-at-startup senses are never registered with this process manager.
    if (snapshots.length === 0 && this.initiallyUnmanagedShepherdOwners.has(agent)) {
      return { kind: "daemon_lifecycle", checkedAt: new Date().toISOString(), enabled: false, processState: "stopped" }
    }
    if (snapshots.length !== 1) throw new Error("actual managed Shepherd process snapshot is unavailable")
    const snapshot = snapshots[0]!
    if (snapshot.status !== "stopped" || snapshot.pid !== null) throw new Error("maintenance requires stopped Shepherd with no active PID")
    return { kind: "daemon_lifecycle", checkedAt: new Date().toISOString(), enabled: false, processState: "stopped" }
  }

  listHealthProbes(): SenseProbe[] {
    // A sense whose process has crashed. The process manager keeps retrying it, so there is no managedName to restart.
    const probes: SenseProbe[] = this.processManager.listAgentSnapshots()
      .filter((snapshot) => snapshot.status === "crashed")
      .map(({ name, errorReason }) => ({ name: `process:${name}`, check: async () => ({ ok: false, detail: errorReason ?? `${name} is not running` }) }))
    for (const [agent, context] of this.contexts.entries()) {
      const runtimeConfig = readRuntimeCredentialConfig(agent)
      const machineRuntimeConfig = readMachineRuntimeCredentialConfig(agent)
      context.facts = senseFactsFromRuntimeConfig(agent, context.senses, runtimeConfig, machineRuntimeConfig, context.workbenchHasStaleBundleEntry)
      if (!context.senses.bluebubbles.enabled || !context.facts.bluebubbles.configured || !machineRuntimeConfig.ok) {
        continue
      }

      // DELIBERATELY no HTTP health probe for BlueBubbles.
      //
      // We used to register `createHttpHealthProbe(...)` here, which GETs the
      // sense's /health endpoint every ~60s with a 5s timeout. On 2026-05-11
      // that caused a death spiral:
      //   1. Sense gets busy with real work (e.g. VLM image describe → 20+s)
      //   2. /health probe times out at 5s
      //   3. Daemon declares the sense "critical" → SIGTERMs it mid-work
      //   4. Sense respawns, recovery loop replays the same inbound message
      //      into the agent's BB session (visible side-effect — an affected
      //      agent saw the same user text injected 76 times)
      //   5. New sense hits the same VLM call, gets killed at 5s, repeat
      //
      // The probe was redundant supervision: dead processes are already
      // recaptured by `processManager`'s child-process exit handler. The
      // probe specifically caught "alive but hung" cases — but the cost
      // (killing genuinely-busy processes and replaying messages) far
      // outweighed the benefit. For "alive but hung" detection we now
      // rely on the agent's own awareness: BB sense's runtime.json carries
      // pendingRecoveryCount + lastRecoveredAt, surfaced in the agent
      // prompt. If recovery has been wedged for too long, the agent can
      // call `restart_runtime` itself (see alpha.598 / PR #723).
      //
      // The respawn-loop guard in processManager is the backstop: even if
      // something else triggers a tight respawn cycle for any reason, the
      // guard fires and refuses further restarts after N attempts in M
      // minutes, so we can never re-enter the 2026-05-11 spiral.
      //
      // What we do watch is the listener's own proof. Its sync loop rewrites
      // runtime.json every 30 s on a timer that turns never block, so a proof
      // ten minutes old means that loop has stopped, not that it is busy. The
      // probe only reads the file; it never calls into the listener.
      probes.push(this.blueBubblesProofProbe(agent))
    }
    return probes
  }

  private blueBubblesProofProbe(agent: string): SenseProbe {
    const managedName = `${agent}:bluebubbles`
    return {
      name: `bluebubbles-proof:${agent}`,
      managedName,
      check: async () => {
        const snapshot = this.processManager.listAgentSnapshots().find((row) => row.name === managedName)
        if (snapshot?.status !== "running") return { ok: true }
        const runtimePath = path.join(this.bundlesRoot, `${agent}.ouro`, "state", "senses", "bluebubbles", "runtime.json")
        const state = fs.existsSync(runtimePath) ? readBlueBubblesRuntimeJson(runtimePath) : null
        // A file caught mid-write says nothing either way.
        if (state?.unreadable) return { ok: true }
        const proofAt = (state && blueBubblesLatestProof(state).at) ?? null
        const processKey = `${snapshot.pid ?? ""}:${snapshot.startedAt ?? ""}`
        // Timed on this daemon's own clock, which stops while the machine sleeps just as the listener's timers do,
        // so waking from sleep or a wall-clock correction never makes a proof look stale.
        const now = this.monotonicNow()
        const watch = this.blueBubblesProofWatch.get(agent)
        if (!watch || watch.process !== processKey || watch.proofAt !== proofAt) {
          const restarts = watch && watch.proofAt === proofAt ? watch.restarts : 0
          this.blueBubblesProofWatch.set(agent, { process: processKey, proofAt, sinceMs: now, restarts })
          return { ok: true }
        }
        const stalledMs = now - watch.sinceMs
        if (stalledMs < BLUEBUBBLES_STALE_PROOF_RESTART_MS * 2 ** Math.min(watch.restarts, BLUEBUBBLES_STALE_PROOF_MAX_DOUBLINGS)) return { ok: true }
        // If the restart brings no new proof either, wait longer before the next one.
        watch.restarts += 1
        watch.sinceMs = now
        const stalledMinutes = Math.round(stalledMs / 60_000)
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.bluebubbles_stale_proof_restart",
          message: "restarting a BlueBubbles listener whose proof stopped updating",
          meta: {
            agent,
            stalledMs,
            lastProofAt: proofAt,
            restarts: watch.restarts,
            nextRestartAfterMs: BLUEBUBBLES_STALE_PROOF_RESTART_MS * 2 ** Math.min(watch.restarts, BLUEBUBBLES_STALE_PROOF_MAX_DOUBLINGS),
          },
        })
        return {
          ok: false,
          detail: proofAt === null
            ? `the BlueBubbles listener has written no BlueBubbles proof in ${stalledMinutes}m; restarting it`
            : `BlueBubbles proof has not changed in ${stalledMinutes}m; restarting the listener`,
        }
      },
    }
  }

  async restartSense(managedName: string): Promise<void> {
    const parsed = parseSenseSnapshotName(managedName)
    if (parsed?.sense === "shepherd" && this.quiescedShepherdOwners.has(parsed.agent)) throw new Error("Shepherd is quiesced for maintenance until daemon restart")
    if (this.processManager.restartAgent) {
      await this.processManager.restartAgent(managedName)
      return
    }
    await this.processManager.startAgent?.(managedName)
  }

  async reviveSense(agent: string, sense: string): Promise<DaemonSenseRow | null> {
    const parsed = parseSenseSnapshotName(`${agent}:${sense}`)
    if (!parsed) return null
    const context = this.contexts.get(parsed.agent)
    if (!context || !context.senses[parsed.sense].enabled) return null

    const managedName = `${parsed.agent}:${parsed.sense}`
    const currentRow = (): DaemonSenseRow | null =>
      this.listSenseRows().find((row) => row.agent === parsed.agent && row.sense === parsed.sense) ?? null
    const runtimeConfig = await refreshRuntimeCredentialConfig(parsed.agent, { preserveCachedOnFailure: true })
    const needsMachineConfig = needsMachineRuntimeConfig(parsed.agent, parsed.sense)
    const machineRuntimeConfig = needsMachineConfig
      ? await refreshMachineRuntimeCredentialConfig(parsed.agent, currentMachineId(), { preserveCachedOnFailure: true })
      : readMachineRuntimeCredentialConfig(parsed.agent)
    context.facts = senseFactsFromRuntimeConfig(parsed.agent, context.senses, runtimeConfig, machineRuntimeConfig, context.workbenchHasStaleBundleEntry)
    if (context.facts[parsed.sense].hostRefused) {
      // Never start iMessage without a declared host account.
      return currentRow()
    }
    this.processManager.resetAgentFailureState?.(managedName)
    await this.processManager.startAgent?.(managedName)
    return currentRow()
  }

  listSenseRows(): DaemonSenseRow[] {
    const runtime = new Map<string, Partial<Record<SenseName, SenseRuntimeInfo>>>()
    const runningSince = new Map<string, number>()
    const workerPids = new Map<string, number>()
    for (const snapshot of this.processManager.listAgentSnapshots()) {
      const parsed = parseSenseSnapshotName(snapshot.name)
      if (!parsed) continue
      const current = runtime.get(parsed.agent) ?? {}
      current[parsed.sense] = runtimeInfoFor(snapshot.status)
      runtime.set(parsed.agent, current)
      if (snapshot.status === "running") {
        const startedMs = Date.parse(snapshot.startedAt ?? "")
        runningSince.set(snapshot.name, Number.isFinite(startedMs) ? startedMs : Number.NEGATIVE_INFINITY)
        if (typeof snapshot.pid === "number") workerPids.set(snapshot.name, snapshot.pid)
      }
    }

    const rows = [...this.contexts.entries()].flatMap(([agent, context]) => {
      context.facts = senseFactsFromRuntimeConfig(
        agent,
        context.senses,
        readRuntimeCredentialConfig(agent),
        readMachineRuntimeCredentialConfig(agent),
        context.workbenchHasStaleBundleEntry,
      )
      const blueBubblesRuntimeFacts = readBlueBubblesRuntimeFacts(agent, this.bundlesRoot, runtime.get(agent)?.bluebubbles)
      const blueBubblesConfigured = context.facts.bluebubbles.configured
      const runtimeInfo: Partial<Record<SenseName, SenseRuntimeInfo>> = {
        cli: { configured: true },
        teams: {
          configured: context.facts.teams.configured,
          ...(runtime.get(agent)?.teams ?? {}),
        },
        bluebubbles: blueBubblesConfigured
          ? {
            configured: true,
            optional: context.facts.bluebubbles.optional,
            ...blueBubblesRuntimeFacts,
          }
          : {
            configured: false,
            optional: context.facts.bluebubbles.optional,
          },
        mail: {
          configured: context.facts.mail.configured,
          ...(runtime.get(agent)?.mail ?? {}),
        },
        voice: {
          configured: context.facts.voice.configured,
          optional: context.facts.voice.optional,
          ...(runtime.get(agent)?.voice ?? {}),
        },
        a2a: {
          configured: context.facts.a2a.configured,
          ...(runtime.get(agent)?.a2a ?? {}),
        },
        telegram: {
          configured: context.facts.telegram.configured,
          ...(runtime.get(agent)?.telegram ?? {}),
        },
        workbench: {
          configured: context.facts.workbench.configured,
        },
        shepherd: {
          configured: context.facts.shepherd.configured,
          optional: context.facts.shepherd.optional,
          // A terminal host this machine never had is not a crashed sense, so a skipped start must not read as an error.
          ...(context.facts.shepherd.optional && !context.facts.shepherd.configured ? {} : runtime.get(agent)?.shepherd ?? {}),
        },
        "app-sessions": {
          configured: context.facts["app-sessions"].configured,
          ...(runtime.get(agent)?.["app-sessions"] ?? {}),
        },
      }
      // A running turn on a sense that has gone quiet for too long makes the sense an error.
      const turns: Partial<Record<SenseName, { snapshot: TurnsInFlightSnapshot; workerPid?: number }>> = {}
      for (const sense of Object.keys(runtimeInfo) as SenseName[]) {
        const since = runningSince.get(`${agent}:${sense}`)
        if (!isWatchedSense(sense) || !context.senses[sense].enabled || since === undefined) continue
        const snapshot = snapshotTurnsInFlight(path.join(this.bundlesRoot, `${agent}.ouro`), sense, Date.now(), undefined, since)
        if (snapshot.activeTurnCount === 0) continue
        turns[sense] = { snapshot, workerPid: workerPids.get(`${agent}:${sense}`) }
        if (snapshot.stalledTurnCount > 0) runtimeInfo[sense] = { ...runtimeInfo[sense], runtime: "error" }
      }
      const inventory = getSenseInventory({ senses: context.senses }, runtimeInfo)
      return inventory.map((entry): DaemonSenseRow => {
        // A shared sense another machine runs under the presence roster is absent here by design, not broken.
        const ownership = entry.enabled && isSharedSense(entry.sense) ? this.presenceOwner(agent, entry.sense) : null
        if (ownership && !ownership.owns) {
          return {
            agent,
            sense: entry.sense,
            label: entry.label,
            enabled: true,
            status: "not_attached",
            detail: ownership.waiting
              ? "starts here once the previous owner lets go (presence handoff)"
              : `runs on ${ownership.ownerName ?? ownership.owner ?? "another machine"} (presence roster)`,
          }
        }
        return {
        agent,
        sense: entry.sense,
        label: entry.label,
        enabled: entry.enabled,
        status: entry.status,
        detail: entry.enabled
          ? entry.sense === "bluebubbles"
            ? blueBubblesConfigured
              ? blueBubblesRuntimeFacts.detail
                ?? context.facts[entry.sense].detail
              : context.facts[entry.sense].detail
            : entry.sense === "app-sessions"
              ? snapshotSummary(readSnapshot(path.join(this.bundlesRoot, `${agent}.ouro`)), Date.now())
              : context.facts[entry.sense].detail
          : entry.sense === "workbench"
            ? WORKBENCH_RUNTIME_INJECTION_DETAIL
            : "not enabled in agent.json",
        ...(entry.enabled && entry.sense === "app-sessions" ? appSessionsLines(path.join(this.bundlesRoot, `${agent}.ouro`), context.senses["app-sessions"], Date.now()) : {}),
        ...(entry.sense === "bluebubbles" && blueBubblesConfigured ? {
          proofMethod: blueBubblesRuntimeFacts.proofMethod,
          lastProofAt: blueBubblesRuntimeFacts.lastProofAt,
          proofAgeMs: blueBubblesRuntimeFacts.proofAgeMs,
          lastFailure: blueBubblesRuntimeFacts.lastFailure,
          failureLayer: blueBubblesRuntimeFacts.failureLayer,
          recoveryAction: blueBubblesRuntimeFacts.recoveryAction,
          pendingRecoveryCount: blueBubblesRuntimeFacts.pendingRecoveryCount,
          failedRecoveryCount: blueBubblesRuntimeFacts.failedRecoveryCount,
          oldestPendingRecoveryAt: blueBubblesRuntimeFacts.oldestPendingRecoveryAt,
          oldestPendingRecoveryAgeMs: blueBubblesRuntimeFacts.oldestPendingRecoveryAgeMs,
          activeTurnCount: blueBubblesRuntimeFacts.activeTurnCount,
          stalledTurnCount: blueBubblesRuntimeFacts.stalledTurnCount,
          oldestActiveTurnStartedAt: blueBubblesRuntimeFacts.oldestActiveTurnStartedAt,
          oldestActiveTurnAgeMs: blueBubblesRuntimeFacts.oldestActiveTurnAgeMs,
        } : {}),
        ...turnWatchFields(turns[entry.sense]),
        }
      })
    })

    emitNervesEvent({
      component: "channels",
      event: "channel.daemon_sense_rows_built",
      message: "built daemon sense status rows",
      meta: {
        rows: rows.map((row) => ({
          agent: row.agent,
          sense: row.sense,
          status: row.status,
        })),
      },
    })

    return rows
  }
}
