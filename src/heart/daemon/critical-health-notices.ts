import * as fs from "fs"
import * as path from "path"
import { getPrivateRuntimePendingDir, PRIVATE_RUNTIME_PENDING, pendingMessageOncePath, pendingMessageUnread, queuePendingMessageOnce } from "../../mind/pending"
import { emitNervesEvent } from "../../nerves/runtime"
import type { DaemonCommand, DaemonHealthResult, DaemonResponse } from "./daemon"
import {
  formatOutageDuration,
  OWNER_OUTAGE_RECOVERY_CONFIRM_MS,
  OWNER_OUTAGE_SIGHTING_GAP_MS,
  OWNER_OUTAGE_THRESHOLD_MS,
} from "./owner-channel-outage"

/**
 * Tells the agent, in a private turn, when a daemon health result stays critical and once more when it clears.
 *
 * On 2026-12-10 a crash left an empty lock file that stopped one agent's context-loss Sentinel. Every check after that
 * was critical, and only the daemon's log said so (#4336). This runs after every health check. It queues one private
 * note per incident and wakes the agent to read it, because habit turns, heartbeats included, never read that queue.
 * An incident is keyed by the result's name; its message changes from check to check.
 */

/** How long an unread note waits before the agent is woken for it again. 60 min: old-receipts-match-their-chat 2026-12-28, rare enough that an agent that can't run costs nothing; guess, not measured */
export const CRITICAL_HEALTH_REWAKE_MS = 60 * 60_000

const DETAIL_CHARS = 300

interface Incident {
  since: string
  /** The last critical check seen before the agent was told. */
  lastCriticalAt: string
  toldAt?: string
  /** Since when it has not been critical, while the incident waits to be called over. */
  clearSince?: string
}

interface NoticeState {
  schemaVersion: 1
  incidents: Record<string, Incident>
  /** Queued notes the agent may not have read yet, as file names in its private queue. */
  unread: string[]
  wakes: number
  lastWakeAt?: string
  /** The newest note the agent was last woken for. */
  wokenFor?: string
}

export type CriticalHealthWakeCommand = Extract<DaemonCommand, { kind: "private.wake" }>

export interface CriticalHealthNoticesOptions {
  /** The agents running here that can be told. */
  agents: () => string[]
  /** Who hears about a result that names none of them, such as the disk. */
  machineAgent: () => string | undefined
  agentRoot: (agent: string) => string
  wake: (command: CriticalHealthWakeCommand) => Promise<DaemonResponse>
  now?: () => number
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function isTime(value: unknown): value is string {
  return typeof value === "string" && Number.isFinite(Date.parse(value))
}

function isIncident(value: unknown): value is Incident {
  return isRecord(value)
    && isTime(value.since)
    && isTime(value.lastCriticalAt)
    && (value.toldAt === undefined || isTime(value.toldAt))
    && (value.clearSince === undefined || isTime(value.clearSince))
}

function readState(file: string): NoticeState {
  const state: NoticeState = { schemaVersion: 1, incidents: {}, unread: [], wakes: 0 }
  let parsed: unknown
  try {
    parsed = JSON.parse(fs.readFileSync(file, "utf-8"))
  } catch {
    return state
  }
  if (!isRecord(parsed) || parsed.schemaVersion !== 1) return state
  if (isRecord(parsed.incidents)) {
    for (const [name, incident] of Object.entries(parsed.incidents)) if (isIncident(incident)) state.incidents[name] = incident
  }
  if (Array.isArray(parsed.unread)) state.unread = parsed.unread.filter((name): name is string => typeof name === "string")
  if (Number.isSafeInteger(parsed.wakes)) state.wakes = parsed.wakes as number
  if (isTime(parsed.lastWakeAt)) state.lastWakeAt = parsed.lastWakeAt
  if (typeof parsed.wokenFor === "string") state.wokenFor = parsed.wokenFor
  return state
}

function writeState(agent: string, file: string, state: NoticeState): void {
  try {
    fs.mkdirSync(path.dirname(file), { recursive: true })
    const temp = `${file}.${process.pid}.tmp`
    fs.writeFileSync(temp, `${JSON.stringify(state, null, 2)}\n`, "utf-8")
    fs.renameSync(temp, file)
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.critical_health_state_write_failed",
      message: "could not save the critical health notices; a restart may repeat one",
      meta: { agent, error: errorText(error) },
    })
  }
}

function plain(message: string): string {
  const flat = message.replace(/\s+/g, " ").trim()
  return flat.length <= DETAIL_CHARS ? flat : `${flat.slice(0, DETAIL_CHARS - 1).trimEnd()}…`
}

function startNote(name: string, incident: Incident, message: string, nowMs: number): string {
  return [
    `The daemon's health check "${name}" has been critical for ${formatOutageDuration(nowMs - Date.parse(incident.since))}, since ${incident.since}.`,
    `It says: ${plain(message)}`,
    "Nothing is blocked. Decide whether it needs you; you'll get one more note when it clears.",
  ].join("\n")
}

function clearNote(name: string, incident: Incident & { clearSince: string }, result: DaemonHealthResult | undefined): string {
  const spell = `It was critical from ${incident.since} to ${incident.clearSince}, ${formatOutageDuration(Date.parse(incident.clearSince) - Date.parse(incident.since))}.`
  if (!result) return `The daemon no longer runs the health check "${name}", so it can't say whether the problem is gone. ${spell}`
  const now = result.status === "warn" ? "is no longer critical, but still a warning" : "is no longer critical"
  return `The daemon's health check "${name}" ${now}. ${spell}\nIt says: ${plain(result.message)}`
}

export class CriticalHealthNotices {
  private readonly options: CriticalHealthNoticesOptions
  private readonly now: () => number
  /** Each agent's state, read from disk once; memory stays the authority when a write fails. */
  private readonly states = new Map<string, NoticeState>()

  constructor(options: CriticalHealthNoticesOptions) {
    this.options = options
    this.now = options.now ?? (() => Date.now())
  }

  /** One pass over a check's results. Resolves once any wake it sent has been answered; the next pass needn't wait. */
  async check(results: DaemonHealthResult[]): Promise<void> {
    const agents = this.options.agents()
    const machineAgent = this.options.machineAgent()
    const recipient = (name: string): string | undefined => {
      const named = name.slice(name.lastIndexOf(":") + 1)
      return name.includes(":") && agents.includes(named) ? named : machineAgent
    }
    for (const agent of agents) if (!this.states.has(agent)) this.states.set(agent, readState(this.stateFile(agent)))
    // When another agent becomes the machine's, the incidents it takes over keep their start time.
    for (const result of results) {
      const state = this.states.get(recipient(result.name) ?? "")
      if (!state || result.status !== "critical" || state.incidents[result.name]) continue
      const known = [...this.states.values()].find((other) => other.incidents[result.name])?.incidents[result.name]
      if (known) state.incidents[result.name] = { since: known.since, lastCriticalAt: known.lastCriticalAt }
    }
    for (const agent of this.states.keys()) if (!agents.includes(agent)) this.states.delete(agent)
    await Promise.all(agents.map(async (agent) => {
      const state = this.states.get(agent)!
      try {
        // An agent already told of an incident follows it to its end, whoever hears about new ones.
        await this.checkAgent(agent, state, results.filter((result) => recipient(result.name) === agent || state.incidents[result.name]?.toldAt))
      } catch (error) {
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.critical_health_notice_failed",
          message: "could not tell the agent about a critical health result; the next check tries again",
          meta: { agent, error: errorText(error) },
        })
      }
    }))
  }

  private stateFile(agent: string): string {
    return path.join(this.options.agentRoot(agent), "state", "critical-health.json")
  }

  private async checkAgent(agent: string, state: NoticeState, results: DaemonHealthResult[]): Promise<void> {
    const pendingDir = getPrivateRuntimePendingDir(agent, this.options.agentRoot(agent))
    const nowMs = this.now()
    const before = JSON.stringify(state)
    let wake: CriticalHealthWakeCommand | null = null
    try {
      this.updateIncidents(agent, state, pendingDir, results, nowMs)
      state.unread = state.unread.filter((name) => pendingMessageUnread(pendingDir, name))
      const rested = !state.lastWakeAt || nowMs - Date.parse(state.lastWakeAt) >= CRITICAL_HEALTH_REWAKE_MS
      const newest = state.unread.at(-1)
      if (newest && (newest !== state.wokenFor || rested)) {
        state.wokenFor = newest
        state.wakes += 1
        state.lastWakeAt = new Date(nowMs).toISOString()
        wake = {
          kind: "private.wake",
          agent,
          reason: "a daemon health check needs attention",
          triggerSource: "daemon-health",
          budgetClass: "scheduled",
          idempotencyKey: `critical-health:${agent}:${state.lastWakeAt}:${state.wakes}`,
          originRefs: [{ kind: "health-notice", id: newest }, { kind: "daemon-entry", id: "health-monitor" }],
        }
      }
    } finally {
      // Saved before the wake, so a restart in the middle of one doesn't repeat it.
      if (JSON.stringify(state) !== before) writeState(agent, this.stateFile(agent), state)
    }
    if (wake) await this.sendWake(wake)
  }

  private updateIncidents(agent: string, state: NoticeState, pendingDir: string, results: DaemonHealthResult[], nowMs: number): void {
    const nowIso = new Date(nowMs).toISOString()
    const tell = (name: string, incident: Incident, kind: "start" | "clear", at: string, content: string): void => {
      // The same id and time after a restart name the same file, so a note is never queued twice.
      const note = { packetId: `critical-health:${name}:${incident.since}:${kind}`, timestamp: Date.parse(at) }
      queuePendingMessageOnce(pendingDir, { ...PRIVATE_RUNTIME_PENDING, ...note, from: "ouro-daemon-health", content })
      state.unread.push(path.basename(pendingMessageOncePath(pendingDir, note)))
      emitNervesEvent({
        level: kind === "start" ? "warn" : "info",
        component: "daemon",
        event: "daemon.critical_health_notice_queued",
        message: kind === "start" ? "queued a note telling the agent a health result is critical" : "queued a note telling the agent a critical health result cleared",
        meta: { agent, name, kind, since: incident.since },
      })
    }

    for (const result of results) {
      if (result.status !== "critical" || (result.repeatsOthers && !state.incidents[result.name])) continue
      const incident = state.incidents[result.name] ??= { since: nowIso, lastCriticalAt: nowIso }
      delete incident.clearSince
      if (incident.toldAt) continue
      // Time nobody watched, such as while the machine slept, doesn't count towards telling the agent.
      if (nowMs - Date.parse(incident.lastCriticalAt) > OWNER_OUTAGE_SIGHTING_GAP_MS) incident.since = nowIso
      incident.lastCriticalAt = nowIso
      if (nowMs - Date.parse(incident.since) < OWNER_OUTAGE_THRESHOLD_MS) continue
      tell(result.name, incident, "start", nowIso, startNote(result.name, incident, result.message, nowMs))
      incident.toldAt = nowIso
    }

    for (const [name, incident] of Object.entries(state.incidents)) {
      const result = results.find((candidate) => candidate.name === name)
      if (result?.status === "critical") continue
      const clearSince = incident.clearSince ??= nowIso
      if (nowMs - Date.parse(clearSince) < OWNER_OUTAGE_RECOVERY_CONFIRM_MS) continue
      if (incident.toldAt) tell(name, incident, "clear", clearSince, clearNote(name, { ...incident, clearSince }, result))
      delete state.incidents[name]
    }
  }

  private async sendWake(command: CriticalHealthWakeCommand): Promise<void> {
    try {
      const answer = await this.options.wake(command)
      const decision = (answer.data as { decision?: { executable?: unknown } } | undefined)?.decision
      if (!answer.ok || decision?.executable !== true) throw new Error(answer.error ?? answer.message ?? "the daemon did not confirm the wake")
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.critical_health_wake_failed",
        message: "could not wake the agent to read a health note; it is tried again while the note is unread",
        meta: { agent: command.agent, error: errorText(error) },
      })
    }
  }
}
