import * as fs from "fs"
import * as path from "path"

import {
  createLogger,
  createNdjsonFileSink,
  createTerminalSink,
  type LogLevel,
  type LogSink,
} from "../../nerves"
import { setNervesEmitter } from "@ouro.bot/friends/observability"

import { emitNervesEvent, setRuntimeLogger } from "../../nerves/runtime"
import { getAgentDaemonLoggingConfigPath, getAgentDaemonLogsDir, getAgentName, getAgentRoot } from "../identity"
import { getOuroCliHome } from "../versioning/ouro-version-manager"

export type RuntimeSink = "terminal" | "ndjson"

export interface RuntimeLoggingConfig {
  level: LogLevel
  sinks: RuntimeSink[]
}

export interface ConfigureDaemonRuntimeLoggerOptions {
  homeDir?: string
  agentName?: string
  configPath?: string
  machine?: boolean
}

type RuntimeProcessName = "daemon" | "ouro" | "ouro-bot" | "bluebubbles" | "mail" | "voice" | "a2a" | "telegram" | "shepherd" | "teams" | "app-sessions"
type LoggingPathTarget = { kind: "agent"; agentName: string } | { kind: "machine" }

const LEGACY_SHARED_RUNTIME_LOGGING: RuntimeLoggingConfig = {
  level: "info",
  sinks: ["terminal", "ndjson"],
}

function defaultLoggingForProcess(processName: RuntimeProcessName): RuntimeLoggingConfig {
  if (processName === "ouro" || processName === "ouro-bot") {
    return {
      level: "info",
      sinks: ["ndjson"],
    }
  }

  // A2A turns are first-class conversations (peers, the release gate): their info-level record, sync timing included, is kept.
  if (processName === "telegram" || processName === "teams" || processName === "a2a") {
    return {
      level: "info",
      sinks: ["terminal", "ndjson"],
    }
  }

  if (processName === "bluebubbles" || processName === "mail" || processName === "voice" || processName === "shepherd" || processName === "app-sessions") {
    return {
      level: "warn",
      sinks: ["terminal", "ndjson"],
    }
  }

  return { ...LEGACY_SHARED_RUNTIME_LOGGING }
}

function isLogLevel(value: unknown): value is LogLevel {
  return value === "debug" || value === "info" || value === "warn" || value === "error"
}

function normalizeSinks(value: unknown, fallback: RuntimeSink[]): RuntimeSink[] {
  if (!Array.isArray(value)) {
    return [...fallback]
  }
  const sinks = value.filter((entry): entry is RuntimeSink => entry === "terminal" || entry === "ndjson")
  return sinks.length > 0 ? [...new Set(sinks)] : [...fallback]
}

function isLegacySharedDefaultConfig(
  candidate: { level?: unknown; sinks?: unknown },
  normalizedLevel: LogLevel,
  normalizedSinks: RuntimeSink[],
): boolean {
  return normalizedLevel === LEGACY_SHARED_RUNTIME_LOGGING.level
    && normalizedSinks.length === LEGACY_SHARED_RUNTIME_LOGGING.sinks.length
    && LEGACY_SHARED_RUNTIME_LOGGING.sinks.every((sink) => normalizedSinks.includes(sink))
    && Object.keys(candidate).every((key) => key === "level" || key === "sinks")
}

function resolveRuntimeLoggingConfig(configPath: string, processName: RuntimeProcessName): RuntimeLoggingConfig {
  const processDefault = defaultLoggingForProcess(processName)
  let parsed: unknown = null
  try {
    const raw = fs.readFileSync(configPath, "utf-8")
    parsed = JSON.parse(raw)
  } catch {
    return { ...processDefault }
  }

  if (!parsed || typeof parsed !== "object") {
    return { ...processDefault }
  }

  const candidate = parsed as { level?: unknown; sinks?: unknown }
  const level = isLogLevel(candidate.level) ? candidate.level : processDefault.level
  const sinks = normalizeSinks(candidate.sinks, processDefault.sinks)

  if ((processName === "ouro" || processName === "ouro-bot")
    && isLegacySharedDefaultConfig(candidate, level, sinks)) {
    return { ...processDefault }
  }

  return {
    level,
    sinks,
  }
}

function machineDaemonLoggingConfigPath(homeDir?: string): string {
  return path.join(getOuroCliHome(homeDir), "daemon", "logging.json")
}

function machineDaemonLogsDir(homeDir?: string): string {
  return path.join(getOuroCliHome(homeDir), "daemon", "logs")
}

function resolveLoggingPathTarget(explicit: string | undefined, homeDir?: string): LoggingPathTarget {
  if (explicit && explicit.trim().length > 0) {
    return { kind: "agent", agentName: explicit.trim() }
  }
  let agentName: string
  try {
    agentName = getAgentName()
  } catch {
    return { kind: "machine" }
  }
  // An --agent argv naming no agent on this machine (a typo, a stand-in, an agent that lives elsewhere) must not
  // create a bundle just to hold a log: a stub of logs and empty folders reads to other agents as that agent's records.
  const bundleRoot = homeDir
    ? path.join(homeDir, "AgentBundles", `${agentName}.ouro`)
    : getAgentRoot(agentName)
  return fs.existsSync(path.join(bundleRoot, "agent.json")) ? { kind: "agent", agentName } : { kind: "machine" }
}

export function configureDaemonRuntimeLogger(
  processName: RuntimeProcessName,
  options: ConfigureDaemonRuntimeLoggerOptions = {},
): void {
  const pathTarget: LoggingPathTarget = options.machine ? { kind: "machine" } : resolveLoggingPathTarget(options.agentName, options.homeDir)
  const configPath = options.configPath
    ?? (pathTarget.kind === "machine"
      ? machineDaemonLoggingConfigPath(options.homeDir)
      : options.homeDir
        ? path.join(options.homeDir, "AgentBundles", `${pathTarget.agentName}.ouro`, "state", "daemon", "logging.json")
        : getAgentDaemonLoggingConfigPath(pathTarget.agentName))
  const config = resolveRuntimeLoggingConfig(configPath, processName)

  const logsDir = pathTarget.kind === "machine"
    ? machineDaemonLogsDir(options.homeDir)
    : options.homeDir
      ? path.join(options.homeDir, "AgentBundles", `${pathTarget.agentName}.ouro`, "state", "daemon", "logs")
      : getAgentDaemonLogsDir(pathTarget.agentName)

  // Rotation policy per daemon ndjson stream (Unit 1c):
  //   25 MB threshold x 5 gzipped generations = ~30 MB peak per stream.
  // Call sites previously relied on the implicit 50 MB default; we now pass
  // the options object explicitly so the policy is visible at the call site.
  const sinks: LogSink[] = config.sinks.map((sinkName) => {
    if (sinkName === "terminal") {
      return createTerminalSink()
    }
    const ndjsonPath = path.join(logsDir, `${processName}.ndjson`)
    return createNdjsonFileSink(ndjsonPath, {
      maxSizeBytes: 25 * 1024 * 1024,
      maxGenerations: 5,
      compress: true,
    })
  })

  const logger = createLogger({
    level: config.level,
    sinks,
  })
  setRuntimeLogger(logger)

  // Wire the @ouro.bot/friends package's observability seam to the harness's real
  // nerves emitter. The package ships a no-op emitNervesEvent by default; this
  // injection forwards the extracted friend model's events into harness nerves so
  // observability isn't lost when friends moved out of the tree. Idempotent.
  setNervesEmitter(emitNervesEvent)

  emitNervesEvent({
    component: "daemon",
    event: "daemon.runtime_logger_configured",
    message: "configured daemon runtime logger",
    meta: {
      processName,
      level: config.level,
      sinks: config.sinks,
      configPath,
      pathTarget,
    },
  })
}
