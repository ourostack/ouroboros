import type { Channel } from "@ouro.bot/friends"

import type { RuntimeMcpServers } from "../repertoire/mcp-manager"
import type { ApprovalSuspensionResult } from "./core"
import type { FrontendTurnEvent, RunSenseTurnOptions, RunSenseTurnResult, TurnFollowUps } from "../senses/shared-turn"
import {
  FrontendJournalStore,
  type FrontendJournalEventType,
  type FrontendJournalRef,
} from "./frontend-journal"
import { emitNervesEvent } from "../nerves/runtime"
import type { ShepherdSession, authorizedShepherdTargets } from "../senses/shepherd/surface"
import type { FrontendJournalEvent } from "./frontend-journal"
import { FrontendSessionConflictError, FrontendTurnConflictError } from "./frontend-turn-errors"
export { FrontendSessionConflictError, FrontendTurnConflictError } from "./frontend-turn-errors"

export interface FrontendTurnRequest {
  turnId: string
  agent: string
  friendId: string
  channel: Channel
  sessionKey: string
  message: string
  shepherdSession?: ShepherdSession
  runtimeMcpServers?: RuntimeMcpServers
  disableTools?: boolean
  ephemeral?: boolean
}

export interface FrontendSessionRef {
  agent: string
  friendId: string
  sessionKey: string
}

export interface FrontendPermissionRequest {
  requestId: string
  turnId: string
  toolCallId: string
  title: string
  options: Array<{ optionId: string; name: string; kind: string }>
}

export interface FrontendTurnResult {
  turnId: string
  outcome: NonNullable<RunSenseTurnResult["turnOutcome"]>
  response: string
  sessionPath: string | null
}

export interface PreparedFrontendTurn {
  request: FrontendTurnRequest
  sessionIdentity: string
  controller: AbortController
  started: boolean
}

type FrontendTurnRunner = (options: RunSenseTurnOptions) => Promise<RunSenseTurnResult>
type FrontendServiceListener = (event: FrontendServiceEvent) => void

export type FrontendApprovalPublisher = (
  type: string,
  data: Record<string, unknown>,
  journalType?: FrontendJournalEventType,
  journalData?: Record<string, unknown>,
) => void

export interface FrontendAuthorityRuntime {
  approvalCoordinatorFactory(input: {
    request: FrontendTurnRequest
    publish: FrontendApprovalPublisher
  }): NonNullable<RunSenseTurnOptions["approvalCoordinatorFactory"]>
  resumeApproval(input: {
    request: FrontendTurnRequest
    suspension: ApprovalSuspensionResult
    signal: AbortSignal
    followUps?: TurnFollowUps
    frontendEventSink: NonNullable<RunSenseTurnOptions["frontendEventSink"]>
  }): Promise<RunSenseTurnResult>
  resolvePermission(requestId: string, optionId: string): boolean
  cancelTurn(turnId: string, reason?: "cancelled" | "abandoned"): void
  pendingPermissions(ref: FrontendSessionRef): FrontendPermissionRequest[]
  close(): void
}

/**
 * An authority runtime created on first use. Its pending approvals live only
 * in memory, so before anything has used it there is nothing pending, nothing
 * to resolve and nothing to cancel, exactly as a fresh runtime would answer.
 * The daemon passes one so that serving no frontend turn never loads the
 * approval runtime and the turn engine it imports.
 */
export function lazyFrontendAuthority(create: () => FrontendAuthorityRuntime): FrontendAuthorityRuntime {
  let runtime: FrontendAuthorityRuntime | null = null
  const get = (): FrontendAuthorityRuntime => {
    if (!runtime) {
      runtime = create()
      emitNervesEvent({ component: "heart", event: "heart.frontend_authority_loaded", message: "frontend approval runtime loaded on first use" })
    }
    return runtime
  }
  return {
    approvalCoordinatorFactory: (input) => get().approvalCoordinatorFactory(input),
    resumeApproval: (input) => get().resumeApproval(input),
    resolvePermission: (requestId, optionId) => runtime?.resolvePermission(requestId, optionId) ?? false,
    cancelTurn: (turnId, reason) => { if (reason) runtime?.cancelTurn(turnId, reason); else runtime?.cancelTurn(turnId) },
    pendingPermissions: (ref) => runtime?.pendingPermissions(ref) ?? [],
    close: () => { runtime?.close() },
  }
}

export interface FrontendServiceEvent {
  agent: string
  friendId: string
  sessionKey: string
  turnId: string
  type: string
  data: Record<string, unknown>
  journalSequence: number | null
  ephemeral: boolean
}

const JOURNALED_FRONTEND_EVENTS = new Set<FrontendJournalEventType>([
  "assistant_delivery",
  "tool_started",
  "tool_completed",
  "structured_output",
  "error",
])

function required(value: string, field: string): string {
  const trimmed = value.trim()
  if (!trimmed) throw new Error(`${field} must be a non-empty string`)
  return trimmed
}

export class FrontendSessionService {
  private readonly activeTurns = new Map<string, AbortController>()
  private readonly activeSessions = new Map<string, string>()
  /** What the person said to each running turn since it started, in order. */
  private readonly followUps = new Map<string, Array<{ messageId: string; text: string; taken: boolean }>>()
  private readonly turnRefs = new Map<string, FrontendSessionRef>()
  private readonly listeners = new Set<FrontendServiceListener>()
  private readonly runner: FrontendTurnRunner
  private readonly journal: FrontendJournalStore | null
  private readonly authority: FrontendAuthorityRuntime | null
  private closed = false
  private readonly shepherdTargets: typeof authorizedShepherdTargets

  constructor(options: {
    runner?: FrontendTurnRunner
    journal?: FrontendJournalStore | null
    authority?: FrontendAuthorityRuntime | null
    shepherdTargets?: typeof authorizedShepherdTargets
  } = {}) {
    // The turn engine and Shepherd load on first use: a daemon that serves no
    // frontend turn never loads the model SDKs and tool registry they import.
    this.runner = options.runner ?? (async (turn) => (await import("../senses/shared-turn")).runSenseTurn(turn))
    this.journal = options.journal ?? null
    this.authority = options.authority ?? null
    this.shepherdTargets = options.shepherdTargets ?? (async (agent, friendId, composerTty) =>
      (await import("../senses/shepherd/surface")).authorizedShepherdTargets(agent, friendId, composerTty))
  }

  listShepherdTargets(agent: string, friendId: string, composerTty?: string): Promise<ShepherdSession[]> {
    if (composerTty !== undefined && !/^\/dev\/[A-Za-z0-9/_-]{1,120}$/.test(composerTty)) throw new Error("composerTty must be a terminal device path")
    return this.shepherdTargets(required(agent, "agent"), required(friendId, "friendId"), composerTty)
  }

  async resolveShepherdSession(agent: string, friendId: string, value: unknown, composerTty?: string): Promise<ShepherdSession> {
    const id = value && typeof value === "object" ? (value as { id?: unknown }).id : undefined
    if (typeof id !== "string") throw new Error("shepherdSession requires a stable UUID")
    const targets = await this.listShepherdTargets(agent, friendId, composerTty)
    const target = targets.find(candidate => candidate.id.toLowerCase() === id.toLowerCase())
    if (!target) throw new Error(`selected Shepherd terminal is unavailable: ${id}`)
    return Object.freeze({ ...target })
  }

  turnStatus(ref: FrontendSessionRef, turnId: string): { state: "active" | "completed" | "incomplete" | "unknown"; events: FrontendJournalEvent[] } {
    const events: FrontendJournalEvent[] = []
    if (this.journal) {
      let afterSequence = 0
      for (;;) {
        const replay = this.loadSession(ref, { afterSequence })
        if (replay.degraded) throw new Error("frontend journal is degraded; turn status is unknown")
        events.push(...replay.events.filter(event => event.turnId === turnId))
        if (!replay.hasMore) break
        afterSequence = replay.events.at(-1)!.sequence
      }
    }
    const activeRef = this.turnRefs.get(turnId)
    const active = activeRef && activeRef.agent === ref.agent && activeRef.friendId === ref.friendId && activeRef.sessionKey === ref.sessionKey
    const terminal = events.some(event => ["turn_completed", "turn_failed", "turn_cancelled"].includes(event.type))
    return { state: terminal ? "completed" : active ? "active" : events.length ? "incomplete" : "unknown", events }
  }

  hasTurn(turnId: string): boolean {
    return this.activeTurns.has(turnId)
  }

  cancelTurn(turnId: string, reason: "cancelled" | "abandoned" = "cancelled"): boolean {
    const controller = this.activeTurns.get(turnId)
    if (!controller || controller.signal.aborted) return false
    controller.abort(reason === "abandoned" ? "frontend_abandoned" : undefined)
    this.authority?.cancelTurn(turnId, reason)
    return true
  }

  /**
   * Say something more to a running turn. False means the turn has ended, so the caller starts a new one. True means the
   * turn holds it: a `user_message` event with this `messageId` says when the turn has read it, and a turn that ends
   * first names it in `unread`. Repeating a `messageId` adds nothing.
   */
  sayToTurn(turnId: string, messageId: string, message: string): boolean {
    const id = required(messageId, "messageId")
    required(message, "message")
    const said = this.followUps.get(turnId)
    if (!said || this.activeTurns.get(turnId)!.signal.aborted) return false
    if (!said.some((one) => one.messageId === id)) said.push({ messageId: id, text: message, taken: false })
    return true
  }

  cancelAllTurns(): number {
    let cancelled = 0
    for (const [turnId, controller] of this.activeTurns) {
      if (controller.signal.aborted) continue
      controller.abort("frontend_abandoned")
      this.authority?.cancelTurn(turnId, "abandoned")
      cancelled += 1
    }
    return cancelled
  }

  subscribe(listener: FrontendServiceListener): () => void {
    this.listeners.add(listener)
    return () => this.listeners.delete(listener)
  }

  resolvePermission(requestId: string, optionId: string): boolean {
    return this.authority?.resolvePermission(required(requestId, "requestId"), required(optionId, "optionId")) ?? false
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    this.authority?.close()
  }

  loadSession(
    ref: FrontendSessionRef,
    options: { afterSequence?: number; limit?: number } = {},
  ) {
    if (!this.journal) throw new Error("frontend journal is unavailable")
    const normalized = {
      agent: required(ref.agent, "agent"),
      friendId: required(ref.friendId, "friendId"),
      sessionId: required(ref.sessionKey, "sessionKey"),
    }
    return {
      ...this.journal.replay(normalized, options),
      pendingPermissions: this.authority?.pendingPermissions({
        agent: normalized.agent,
        friendId: normalized.friendId,
        sessionKey: normalized.sessionId,
      }) ?? [],
    }
  }

  prepareTurn(request: FrontendTurnRequest): PreparedFrontendTurn {
    const turnId = required(request.turnId, "turnId")
    const normalized: FrontendTurnRequest = {
      ...request,
      turnId,
      agent: required(request.agent, "agent"),
      friendId: required(request.friendId, "friendId"),
      sessionKey: required(request.sessionKey, "sessionKey"),
      message: (required(request.message, "message"), request.message),
      ...(request.shepherdSession ? { shepherdSession: Object.freeze({ ...request.shepherdSession }) } : {}),
    }
    if (this.activeTurns.has(turnId)) throw new FrontendTurnConflictError(turnId)
    if (this.journal && this.turnStatus(normalized, turnId).state !== "unknown") throw new FrontendTurnConflictError(turnId)
    const sessionIdentity = [normalized.agent, normalized.friendId, normalized.channel, normalized.sessionKey].join("\0")
    if (this.activeSessions.has(sessionIdentity)) throw new FrontendSessionConflictError(normalized.sessionKey)

    const controller = new AbortController()
    this.activeTurns.set(turnId, controller)
    this.turnRefs.set(turnId, normalized)
    this.activeSessions.set(sessionIdentity, turnId)
    if (!normalized.ephemeral) this.followUps.set(turnId, [])
    return { request: normalized, sessionIdentity, controller, started: false }
  }

  async runTurn(request: FrontendTurnRequest): Promise<FrontendTurnResult> {
    return this.runPreparedTurn(this.prepareTurn(request))
  }

  async runPreparedTurn(prepared: PreparedFrontendTurn): Promise<FrontendTurnResult> {
    if (prepared.started) throw new Error(`frontend turn already started: ${prepared.request.turnId}`)
    prepared.started = true
    const normalized = prepared.request
    const turnId = normalized.turnId
    const sessionIdentity = prepared.sessionIdentity
    const controller = prepared.controller
    const said = this.followUps.get(turnId) ?? [] // an observe-only turn takes nothing
    const waiting = () => said.filter((one) => !one.taken)
    const followUps: TurnFollowUps = {
      waiting: () => waiting().length > 0,
      take: () => waiting().map((one) => {
        one.taken = true
        this.publish(normalized, "user_message", { text: one.text, messageId: one.messageId }, "user_message")
        return { text: one.text }
      }),
    }
    // Nothing more can be said once the turn is ending: the caller hears false, or its message is named here.
    const unread = () => {
      this.followUps.delete(turnId)
      const messageIds = waiting().map((one) => one.messageId)
      return messageIds.length ? { unread: messageIds } : {}
    }
    try {
      const cutOff = normalized.ephemeral ? [] : this.cutOffMessages(normalized)
      this.publish(normalized, "user_message", { text: normalized.message }, "user_message")
      this.publish(normalized, "turn_started", {}, "turn_started")
      const frontendEventSink = {
        onEvent: (event: FrontendTurnEvent) => this.publishFrontendEvent(normalized, event),
      }
      const approvalCoordinatorFactory = normalized.ephemeral
        ? undefined
        : this.authority?.approvalCoordinatorFactory({
          request: normalized,
          publish: (...event) => this.publish(normalized, ...event),
        })
      let result = await this.runner({
        agentName: normalized.agent,
        friendId: normalized.friendId,
        channel: normalized.channel,
        sessionKey: normalized.sessionKey,
        userMessage: cutOff.length
          ? `[Ouro stopped while you were answering here, so you never finished answering this. You may already have done part of it: check before you do any of it again, and say what became of it.\n\n${cutOff.join("\n\n")}\n\nThe new message follows.]\n\n${normalized.message}`
          : normalized.message,
        ...(normalized.shepherdSession ? { shepherdSession: normalized.shepherdSession } : {}),
        signal: controller.signal,
        latencyMode: "live",
        // The frontend socket's caller names the friend and channel, as agent.senseTurn's does, so it is a socket turn.
        toolContext: { turnOrigin: "socket" },
        frontendEventSink,
        followUps,
        ...(normalized.disableTools ? { disableTools: true } : {}),
        ...(normalized.ephemeral ? { disablePersistence: true } : {}),
        ...(approvalCoordinatorFactory ? { approvalCoordinatorFactory } : {}),
        ...(normalized.runtimeMcpServers ? { runtimeMcpServers: normalized.runtimeMcpServers } : {}),
      })
      let suspensionRounds = 0
      while (result.turnOutcome === "suspended") {
        if (!result.suspension) throw new Error(`frontend turn ${turnId} omitted its approval suspension`)
        if (!this.authority) throw new Error(`frontend turn ${turnId} suspended without an authority runtime`)
        suspensionRounds += 1
        if (suspensionRounds > 8) throw new Error(`frontend turn ${turnId} exceeded its approval suspension limit`)
        result = await this.authority.resumeApproval({
          request: normalized,
          suspension: result.suspension,
          signal: controller.signal,
          followUps,
          frontendEventSink,
        })
      }
      if (!result.turnOutcome) throw new Error(`frontend turn ${turnId} omitted its outcome`)
      const frontendResult: FrontendTurnResult = {
        turnId,
        outcome: result.turnOutcome,
        response: result.response,
        sessionPath: result.sessionPath ?? null,
      }
      const terminalType: FrontendJournalEventType = result.turnOutcome === "aborted"
        ? "turn_cancelled"
        : result.turnOutcome === "errored"
          ? "turn_failed"
          : "turn_completed"
      this.publish(normalized, terminalType, { result: frontendResult, ...unread() }, terminalType)
      return frontendResult
    } catch (error) {
      this.publish(normalized, "turn_failed", {
        error: error instanceof Error ? error.message : String(error),
        ...unread(),
      }, "turn_failed")
      throw error
    } finally {
      this.activeTurns.delete(turnId)
      this.turnRefs.delete(turnId)
      this.followUps.delete(turnId)
      this.activeSessions.delete(sessionIdentity)
    }
  }

  /** What the person said since the last turn that ended: the process died before it saved those words to the agent's session. */
  private cutOffMessages(request: FrontendTurnRequest): string[] {
    const ref = { agent: request.agent, friendId: request.friendId, sessionId: request.sessionKey }
    let said: string[] = []
    for (const event of this.journal?.replay(ref, { limit: Number.MAX_SAFE_INTEGER }).events ?? []) {
      if (event.type === "user_message") said.push(String(event.data.text))
      else if (event.type === "turn_completed" || event.type === "turn_failed" || event.type === "turn_cancelled") said = []
    }
    return said
  }

  private publishFrontendEvent(request: FrontendTurnRequest, event: FrontendTurnEvent): void {
    const journalType = JOURNALED_FRONTEND_EVENTS.has(event.type as FrontendJournalEventType)
      ? event.type as FrontendJournalEventType
      : undefined
    this.publish(request, event.type, event.data, journalType)
  }

  private publish(
    request: FrontendTurnRequest,
    type: string,
    data: Record<string, unknown>,
    journalType?: FrontendJournalEventType,
    journalData = data,
  ): void {
    const journalRef: FrontendJournalRef = {
      agent: request.agent,
      friendId: request.friendId,
      sessionId: request.sessionKey,
    }
    const journalSequence = !request.ephemeral && this.journal && journalType
      ? this.journal.append(journalRef, { turnId: request.turnId, type: journalType, data: journalData }).sequence
      : null
    const event: FrontendServiceEvent = {
      ...journalRef,
      sessionKey: journalRef.sessionId,
      turnId: request.turnId,
      type,
      data,
      journalSequence,
      ephemeral: request.ephemeral === true,
    }
    for (const listener of this.listeners) {
      try {
        listener(event)
      } catch (error) {
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.frontend_listener_error",
          message: "frontend session listener failed",
          meta: { type, error: error instanceof Error ? error.message : String(error) },
        })
      }
    }
  }
}
