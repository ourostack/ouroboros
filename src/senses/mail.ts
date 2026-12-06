import * as fs from "node:fs"
import * as path from "node:path"
import type { AddressInfo } from "node:net"
import { emitNervesEvent } from "../nerves/runtime"
import { getAgentRoot } from "../heart/identity"
import { readRuntimeCredentialConfig, refreshRuntimeCredentialConfig } from "../heart/runtime-credentials"
import { getPrivateRuntimePendingDir } from "../mind/pending"
import { scanMailScreenerAttention } from "../mailroom/attention"
import { readMailroomRegistry, resolveMailroomReader, type MailroomReaderResolution, type MailroomRuntimeConfig } from "../mailroom/reader"
import { startMailroomIngress, type MailroomIngressServers, type MailroomSmtpIngressOptions } from "../mailroom/smtp-ingress"
import type { MailroomRegistry } from "../mailroom/core"

/**
 * Whether every mail key the public registry declares for this agent has a
 * private half in the agent's vault.
 *
 * `could-not-verify` is not a soft `absent`: it means the probe never got a
 * trustworthy answer (registry unreadable, vault read unavailable, registry
 * declares nothing to check). Collapsing it into `absent` would cry wolf on
 * every locked vault; collapsing it into `covered` would reproduce the silence
 * that let `mail_my-agent-hey_0000000000000000` go unnoticed for 23 hours.
 */
export type MailKeyCoverageStatus = "covered" | "absent" | "could-not-verify"

export interface MailKeyCoverage {
  status: MailKeyCoverageStatus
  /** Key ids the registry declares for this agent (empty when unverifiable). */
  declaredKeyIds: string[]
  /** Declared key ids with no usable private half in the vault. */
  absentKeyIds: string[]
  /** Why the probe could not answer, or null when it did. */
  reason: string | null
  checkedAt: string
}

export interface MailSenseRuntimeState {
  schemaVersion: 1
  agentName: string
  status: "running" | "stopped"
  mailboxAddress: string
  smtpPort: number | null
  httpPort: number | null
  host: string
  storeKind: string
  storeLabel: string
  lastScanAt: string | null
  lastQueuedCount: number
  keyCoverage: MailKeyCoverage
  updatedAt: string
}

export interface MailSenseApp {
  runtimeStatePath: string
  attentionStatePath: string
  smtpPort: number | null
  httpPort: number | null
  stop(): Promise<void>
}

export interface MailSenseAppOptions {
  agentName: string
  now?: () => number
  refreshRuntime?: typeof refreshRuntimeCredentialConfig
  resolveReader?: (agentName: string) => MailroomReaderResolution
  readRegistry?: (config: MailroomRuntimeConfig) => Promise<MailroomRegistry>
  startIngress?: (options: MailroomSmtpIngressOptions & { smtpPort: number; httpPort: number; host?: string }) => MailroomIngressServers
  setIntervalFn?: (callback: () => void, ms: number) => unknown
  clearIntervalFn?: (timer: unknown) => void
}

function readRegistry(registryPath: string): MailroomRegistry {
  return JSON.parse(fs.readFileSync(registryPath, "utf-8")) as MailroomRegistry
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function unverifiableCoverage(checkedAt: string, reason: string): MailKeyCoverage {
  return { status: "could-not-verify", declaredKeyIds: [], absentKeyIds: [], reason, checkedAt }
}

/**
 * Key ids the registry says mail can currently be encrypted to for this agent.
 *
 * Filtered to this agent because the hosted registry is domain-wide: counting
 * every agent's records would report another agent's keys as absent on every
 * cycle, and a check that always fails is a check operators learn to ignore.
 *
 * The match is case-insensitive. The harness sends `agentId: agent` verbatim to
 * hosted Mail Control while this repo's own hosted ensure-response fixture
 * returns the lowercased form for that same request, so a registry record's
 * agent id can differ from the sense's agent name by case alone. Case-sensitive
 * matching would then declare nothing and report `could-not-verify` forever —
 * the same silence this probe exists to end. Widening the match cannot produce
 * a false `absent` unless two agents differ only by case, which the store and
 * address resolvers could not tell apart either.
 */
function registryDeclaredKeyIds(registry: MailroomRegistry, agentName: string): string[] {
  const wanted = agentName.toLowerCase()
  const isThisAgent = (agentId: string): boolean => agentId.toLowerCase() === wanted
  const declared = registry.mailboxes.filter((mailbox) => isThisAgent(mailbox.agentId)).map((mailbox) => mailbox.keyId)
  return [...new Set(declared.filter((keyId) => keyId.trim().length > 0))]
}

/**
 * Mail key ids the vault can actually decrypt with, read fresh rather than
 * taken from the reader resolution captured at sense startup — a sense that has
 * been up for days would otherwise measure a key set the vault has since
 * changed, and report a rotation as a loss.
 *
 * Throws rather than returning empty when the read is untrustworthy, so the
 * caller classifies it `could-not-verify` instead of `absent`. An empty-but-
 * present `privateKeys` record is a real observation and is not a throw.
 */
function vaultMailKeyIds(agentName: string): string[] {
  const runtime = readRuntimeCredentialConfig(agentName)
  if (!runtime.ok) throw new Error(`vault ${runtime.itemPath} read is ${runtime.reason}`)
  const mailroom = runtime.config.mailroom
  const privateKeys = isRecord(mailroom) ? mailroom.privateKeys : undefined
  if (!isRecord(privateKeys)) throw new Error(`vault ${runtime.itemPath} has no mailroom.privateKeys record`)
  return Object.entries(privateKeys)
    .filter((entry) => typeof entry[1] === "string" && entry[1].trim().length > 0)
    .map((entry) => entry[0])
}

/**
 * Never throws: every failure degrades to `could-not-verify`. `scan()` is
 * awaited during sense startup, so a throw here would stop the mail sense from
 * starting — an integrity probe must not be able to take mail down.
 */
async function computeMailKeyCoverage(input: {
  agentName: string
  config: MailroomRuntimeConfig
  readRegistry: (config: MailroomRuntimeConfig) => Promise<MailroomRegistry>
  checkedAt: string
}): Promise<MailKeyCoverage> {
  try {
    const registry = await input.readRegistry(input.config)
    const declaredKeyIds = registryDeclaredKeyIds(registry, input.agentName)
    if (declaredKeyIds.length === 0) {
      // Nothing to check against is not the same as nothing wrong: reporting
      // `covered` for an empty declaration would turn an unprovisioned or
      // wrong registry into a green light.
      return unverifiableCoverage(input.checkedAt, `mailroom registry declares no mail keys for ${input.agentName}`)
    }
    const present = new Set(vaultMailKeyIds(input.agentName))
    const absentKeyIds = declaredKeyIds.filter((keyId) => !present.has(keyId))
    return {
      status: absentKeyIds.length === 0 ? "covered" : "absent",
      declaredKeyIds,
      absentKeyIds,
      reason: null,
      checkedAt: input.checkedAt,
    }
  } catch (error) {
    return unverifiableCoverage(input.checkedAt, error instanceof Error ? error.message : String(error))
  }
}

/**
 * Coverage has to push, not wait to be asked. `ouro doctor` is on-demand — it
 * has no scheduled invocation — so a doctor line alone leaves a gap invisible
 * until someone happens to run it, which is how `mail_my-agent-hey_0000000000000000`
 * stayed unnoticed for 23 hours while mail encrypted to it piled up unreadable.
 */
function emitMailKeyCoverageEvents(agentName: string, coverage: MailKeyCoverage): void {
  emitNervesEvent({
    component: "senses",
    event: "senses.mail_key_coverage_recorded",
    message: "mail key coverage recorded",
    meta: {
      agentName,
      status: coverage.status,
      declaredCount: coverage.declaredKeyIds.length,
      absentCount: coverage.absentKeyIds.length,
      reason: coverage.reason,
    },
  })
  if (coverage.status !== "absent") return
  emitNervesEvent({
    level: "error",
    component: "senses",
    event: "senses.mail_key_coverage_absent",
    message: `mailroom registry declares mail keys with no private half in ${agentName}'s vault: ${coverage.absentKeyIds.join(", ")}`,
    meta: {
      agentName,
      absentKeyIds: coverage.absentKeyIds,
      declaredKeyIds: coverage.declaredKeyIds,
    },
  })
}

function validPort(value: number | undefined): number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 65535 ? value : 0
}

function serverAddress(server: unknown): string | AddressInfo | null {
  const direct = server as { address?: () => string | AddressInfo | null }
  if (typeof direct.address === "function") return direct.address()
  const wrapped = server as { server?: { address?: () => string | AddressInfo | null } }
  if (typeof wrapped.server?.address === "function") return wrapped.server.address()
  return null
}

function serverPort(server: unknown): number | null {
  const address = serverAddress(server)
  if (!address || typeof address !== "object") return null
  return typeof address.port === "number" ? address.port : null
}

function listeningServer(server: unknown): { listening?: boolean; once?: (event: string, callback: () => void) => void } | null {
  const wrapped = server as { server?: { listening?: boolean; once?: (event: string, callback: () => void) => void } }
  if (typeof wrapped.server?.once === "function") return wrapped.server
  const direct = server as { listening?: boolean; once?: (event: string, callback: () => void) => void }
  return typeof direct.once === "function" ? direct : null
}

function waitForListening(server: unknown): Promise<void> {
  if (serverAddress(server)) return Promise.resolve()
  const listening = listeningServer(server)
  if (!listening) return new Promise((resolve) => setImmediate(resolve))
  if (listening.listening) return Promise.resolve()
  return new Promise((resolve) => listening.once?.("listening", resolve))
}

function runtimeStatePath(agentName: string): string {
  return path.join(getAgentRoot(agentName), "state", "senses", "mail", "runtime.json")
}

function attentionStatePath(agentName: string): string {
  return path.join(getAgentRoot(agentName), "state", "senses", "mail", "attention.json")
}

function writeRuntimeState(filePath: string, state: MailSenseRuntimeState): void {
  fs.mkdirSync(path.dirname(filePath), { recursive: true })
  fs.writeFileSync(filePath, `${JSON.stringify(state, null, 2)}\n`, "utf-8")
  emitNervesEvent({
    component: "senses",
    event: "senses.mail_sense_runtime_state_written",
    message: "mail sense runtime state written",
    meta: { agentName: state.agentName, status: state.status, lastQueuedCount: state.lastQueuedCount },
  })
}

function closeServer(server: { close(callback: () => void): unknown }): Promise<void> {
  return new Promise((resolve) => {
    server.close(resolve)
  })
}

export async function startMailSenseApp(options: MailSenseAppOptions): Promise<MailSenseApp> {
  const now = options.now ?? (() => Date.now())
  /* v8 ignore next -- production wiring uses the default vault refresh; tests inject a deterministic refresh. @preserve */
  const refreshRuntime = options.refreshRuntime ?? refreshRuntimeCredentialConfig
  await refreshRuntime(options.agentName, { preserveCachedOnFailure: true }).catch(() => undefined)
  const resolved = options.resolveReader
    ? options.resolveReader(options.agentName)
    : resolveMailroomReader(options.agentName)
  if (!resolved.ok) {
    throw new Error(resolved.error)
  }
  const hostedReaderOnly = resolved.storeKind === "azure-blob" && !resolved.config.registryPath
  if (!resolved.config.registryPath && !hostedReaderOnly) {
    throw new Error(`missing mailroom.registryPath for ${options.agentName}; agent-runnable repair: 'ouro connect mail --agent ${options.agentName}'`)
  }

  const host = resolved.config.host ?? "127.0.0.1"
  const ingress = hostedReaderOnly
    ? null
    : (options.startIngress ?? startMailroomIngress)({
        registry: readRegistry(resolved.config.registryPath!),
        store: resolved.store,
        smtpPort: validPort(resolved.config.smtpPort),
        httpPort: validPort(resolved.config.httpPort),
        host,
      })
  if (ingress) {
    await Promise.all([
      waitForListening(ingress.smtp),
      waitForListening(ingress.health),
    ])
  }
  const activeSmtpPort = () => ingress ? serverPort(ingress.smtp) : null
  const activeHttpPort = () => ingress ? serverPort(ingress.health) : null
  const runtimePath = runtimeStatePath(options.agentName)
  const attentionPath = attentionStatePath(options.agentName)
  let lastScanAt: string | null = null
  let lastQueuedCount = 0
  let lastKeyCoverage = unverifiableCoverage(new Date(now()).toISOString(), "mail key coverage not probed yet")

  const scan = async () => {
    const scanStartedAt = new Date(now()).toISOString()
    let queuedCount = 0

    try {
      const screener = await scanMailScreenerAttention({
        agentName: options.agentName,
        store: resolved.store,
        pendingDir: getPrivateRuntimePendingDir(options.agentName),
        statePath: attentionPath,
        now,
      })
      queuedCount += screener.queued.length
    } catch (error) {
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.mail_sense_scan_error",
        message: "mail sense attention scan failed",
        meta: { agentName: options.agentName, error: error instanceof Error ? error.message : String(error) },
      })
    }

    lastKeyCoverage = await computeMailKeyCoverage({
      agentName: options.agentName,
      config: resolved.config,
      readRegistry: options.readRegistry ?? readMailroomRegistry,
      checkedAt: scanStartedAt,
    })
    emitMailKeyCoverageEvents(options.agentName, lastKeyCoverage)

    lastScanAt = scanStartedAt
    lastQueuedCount = queuedCount
    writeRuntimeState(runtimePath, {
      schemaVersion: 1,
      agentName: options.agentName,
      status: "running",
      mailboxAddress: resolved.config.mailboxAddress,
      smtpPort: activeSmtpPort(),
      httpPort: activeHttpPort(),
      host,
      storeKind: resolved.storeKind,
      storeLabel: resolved.storeLabel,
      lastScanAt,
      lastQueuedCount,
      keyCoverage: lastKeyCoverage,
      updatedAt: new Date(now()).toISOString(),
    })
  }

  await scan()
  const intervalMs = Math.max(5_000, resolved.config.attentionIntervalMs ?? 30_000)
  const timer = (options.setIntervalFn ?? ((callback, ms) => setInterval(callback, ms)))(() => {
    void scan()
  }, intervalMs)

  emitNervesEvent({
    component: "senses",
    event: "senses.mail_sense_started",
    message: "mail sense started",
    meta: {
      agentName: options.agentName,
      mailboxAddress: resolved.config.mailboxAddress,
      smtpPort: activeSmtpPort(),
      httpPort: activeHttpPort(),
      intervalMs,
    },
  })

  return {
    runtimeStatePath: runtimePath,
    attentionStatePath: attentionPath,
    smtpPort: activeSmtpPort(),
    httpPort: activeHttpPort(),
    async stop() {
      ;(options.clearIntervalFn ?? ((activeTimer) => clearInterval(activeTimer as NodeJS.Timeout)))(timer)
      if (ingress) {
        await Promise.all([
          closeServer(ingress.smtp),
          closeServer(ingress.health),
        ])
      }
      writeRuntimeState(runtimePath, {
        schemaVersion: 1,
        agentName: options.agentName,
        status: "stopped",
        mailboxAddress: resolved.config.mailboxAddress,
        smtpPort: activeSmtpPort(),
        httpPort: activeHttpPort(),
        host,
        storeKind: resolved.storeKind,
        storeLabel: resolved.storeLabel,
        lastScanAt,
        lastQueuedCount,
        keyCoverage: lastKeyCoverage,
        updatedAt: new Date(now()).toISOString(),
      })
      emitNervesEvent({
        component: "senses",
        event: "senses.mail_sense_stopped",
        message: "mail sense stopped",
        meta: { agentName: options.agentName },
      })
    },
  }
}
