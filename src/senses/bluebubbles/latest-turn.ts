import { randomUUID } from "node:crypto"

import { emitNervesEvent } from "../../nerves/runtime"

export interface BlueBubblesObservationHints {
  chatGuid?: string | null
  chatIdentifier?: string | null
}

export interface BlueBubblesObservationReservation {
  readonly observationEpoch: string
  readonly ordinal: number
  readonly hints: readonly string[]
}

export interface BlueBubblesObservationBatch {
  readonly highOrdinal: number
  readonly size: number
  readonly beforeTimestamp: number
}

export interface CanonicalBlueBubblesChat {
  chatGuid: string
  chatIdentifier?: string
  sessionKey: string
}

export interface BlueBubblesLatestTurnCapability {
  readonly ordinal: number
  readonly chatKey: string
  readonly canonicalChat: CanonicalBlueBubblesChat
  readonly signal: AbortSignal
}

export type BlueBubblesPromotionResult =
  | { status: "promoted"; capability: BlueBubblesLatestTurnCapability }
  /** A newer message already has the chat. The capability is spent: it still lets the message reach its session in order, but never runs a turn or sends. */
  | { status: "stale"; capability: BlueBubblesLatestTurnCapability }
  | { status: "unresolved" }

export interface BlueBubblesPromotionOptions {
  allowSameGenerationRetry?: boolean
}

interface PendingObservation {
  reservation: BlueBubblesObservationReservation
  hints: Set<string>
  settled: Promise<void>
  settle: () => void
  /** A webhook arrival being handled now, alongside the others; recovery works through its own lane in order. */
  live?: boolean
  /** Parked until recovery handles it, so nothing newer waits for it to arrive first. */
  retained?: boolean
}

interface ChatLane {
  highWater: number
  current: InternalCapability | null
}

interface InternalCapability extends BlueBubblesLatestTurnCapability {
  controller: AbortController
}

const AMBIGUOUS_IDENTIFIER = Symbol("ambiguous-bluebubbles-identifier")
const UNRESOLVED_SCHEDULING_KEY = "unresolved:*"
const pending = new Map<number, PendingObservation>()
const lanes = new Map<string, ChatLane>()
const identifierBindings = new Map<string, string | typeof AMBIGUOUS_IDENTIFIER>()
const reservationHints = new WeakMap<BlueBubblesObservationReservation, Set<string>>()
const liveReservations = new WeakSet<BlueBubblesObservationReservation>()
const batchReservations = new WeakMap<BlueBubblesObservationBatch, Set<number>>()
const observationEpoch = `${new Date().toISOString()}/${randomUUID()}`
let nextOrdinal = 0

function clean(value: string | null | undefined): string | null {
  const trimmed = value?.trim()
  return trimmed && trimmed.toLowerCase() !== "unknown" ? trimmed : null
}

function canonicalIdentifier(value: string | null | undefined): string | null {
  const trimmed = clean(value)
  if (!trimmed) return null
  if (trimmed.includes("@")) return trimmed.toLowerCase()
  if (/^[+\d\s().-]+$/.test(trimmed)) {
    const compact = trimmed.replace(/[^\d+]/g, "")
    if (compact) return compact
  }
  return trimmed
}

function guidAlias(guid: string): string {
  return `guid:${guid}`
}

function identifierAlias(identifier: string): string {
  return `identifier:${identifier}`
}

function observationHints(input: BlueBubblesObservationHints): string[] {
  const guid = clean(input.chatGuid)
  const identifier = canonicalIdentifier(input.chatIdentifier)
  return [
    ...(guid ? [guidAlias(guid)] : []),
    ...(identifier ? [identifierAlias(identifier)] : []),
  ]
}

function settlePending(ordinal: number): void {
  const entry = pending.get(ordinal)
  if (!entry) return
  pending.delete(ordinal)
  entry.settle()
}

function createReservation(
  ordinal: number,
  input: BlueBubblesObservationHints,
  live = false,
): BlueBubblesObservationReservation {
  const knownHints = new Set(observationHints(input))
  const reservation = Object.freeze({
    observationEpoch,
    ordinal,
    get hints(): readonly string[] {
      return Object.freeze([...knownHints])
    },
  })
  reservationHints.set(reservation, knownHints)
  if (live) liveReservations.add(reservation)
  let settle!: () => void
  const settled = new Promise<void>((resolve) => {
    settle = resolve
  })
  pending.set(ordinal, {
    reservation,
    hints: new Set(knownHints),
    settled,
    settle,
    live,
  })
  return reservation
}

/** `live` marks a webhook arrival, which newer arrivals in its chat wait for before they take the lane. */
export function reserveObservation(
  input: BlueBubblesObservationHints,
  options: { live?: boolean } = {},
): BlueBubblesObservationReservation {
  return createReservation(++nextOrdinal, input, options.live === true)
}

export function beginObservationBatch(size: number): BlueBubblesObservationBatch {
  if (!Number.isSafeInteger(size) || size <= 0) throw new Error("bluebubbles_observation_batch_size_invalid")
  // BlueBubbles' `before` filter is inclusive. Subtract one millisecond so a
  // row created in the same clock tick after this reservation cannot be
  // backdated into the already-reserved ordinal range.
  const batch = Object.freeze({
    highOrdinal: nextOrdinal + size,
    size,
    beforeTimestamp: Date.now() - 1,
  })
  nextOrdinal = batch.highOrdinal
  batchReservations.set(batch, new Set())
  return batch
}

export function reserveObservationFromBatch(
  batch: BlueBubblesObservationBatch,
  newestOffset: number,
  input: BlueBubblesObservationHints,
): BlueBubblesObservationReservation {
  const used = batchReservations.get(batch)
  if (!used || !Number.isSafeInteger(newestOffset) || newestOffset < 0 || newestOffset >= batch.size) {
    throw new Error("bluebubbles_observation_batch_offset_invalid")
  }
  const ordinal = batch.highOrdinal - newestOffset
  if (used.has(ordinal)) throw new Error("bluebubbles_observation_batch_offset_reused")
  used.add(ordinal)
  return createReservation(ordinal, input)
}

export function clearPending(reservation: BlueBubblesObservationReservation): void {
  settlePending(reservation.ordinal)
}

/** Makes a reservation pending again: in flight once more, or `retained` while it waits for recovery. */
export function reactivateObservation(
  reservation: BlueBubblesObservationReservation,
  options: { retained?: boolean } = {},
): void {
  const existing = pending.get(reservation.ordinal)
  if (existing && !(options.retained && !existing.retained)) {
    existing.retained = options.retained
    return
  }
  // Parking an in-flight observation settles it, which wakes newer arrivals waiting on it; it stays pending as retained.
  if (existing) settlePending(reservation.ordinal)
  const knownHints = reservationHints.get(reservation)
  if (!knownHints) throw new Error("bluebubbles_observation_reservation_unknown")
  let settle!: () => void
  const settled = new Promise<void>((resolve) => {
    settle = resolve
  })
  pending.set(reservation.ordinal, {
    reservation,
    hints: new Set(knownHints),
    settled,
    settle,
    live: liveReservations.has(reservation),
    retained: options.retained,
  })
}

export function mergeObservationReservations(
  primary: BlueBubblesObservationReservation,
  duplicate: BlueBubblesObservationReservation,
): BlueBubblesObservationReservation {
  if (primary === duplicate) return primary
  const primaryHints = reservationHints.get(primary)
  const duplicateHints = reservationHints.get(duplicate)
  if (!primaryHints || !duplicateHints) throw new Error("bluebubbles_observation_reservation_unknown")
  for (const hint of duplicateHints) primaryHints.add(hint)
  const primaryPending = pending.get(primary.ordinal)
  if (primaryPending) {
    for (const hint of duplicateHints) primaryPending.hints.add(hint)
  }
  settlePending(duplicate.ordinal)
  return primary
}

function bindIdentifier(identifier: string, guid: string): boolean {
  const existing = identifierBindings.get(identifier)
  if (existing === undefined) {
    identifierBindings.set(identifier, guid)
    return true
  }
  if (existing === guid) return true
  identifierBindings.set(identifier, AMBIGUOUS_IDENTIFIER)
  return false
}

function resolveCanonicalChat(input: BlueBubblesObservationHints): CanonicalBlueBubblesChat | null {
  const inputGuid = clean(input.chatGuid)
  const observedIdentifier = clean(input.chatIdentifier)
  const identifier = canonicalIdentifier(input.chatIdentifier)
  let guid = inputGuid
  if (guid && identifier) bindIdentifier(identifier, guid)
  if (!guid && identifier) {
    const binding = identifierBindings.get(identifier)
    if (typeof binding === "string") guid = binding
  }
  if (!guid) return null
  return {
    chatGuid: guid,
    ...(observedIdentifier && identifier && identifierBindings.get(identifier) === guid
      ? { chatIdentifier: observedIdentifier }
      : {}),
    sessionKey: `chat:${guid}`,
  }
}

export function promote(
  reservation: BlueBubblesObservationReservation,
  input: BlueBubblesObservationHints,
  options: BlueBubblesPromotionOptions = {},
): BlueBubblesPromotionResult {
  const canonicalChat = resolveCanonicalChat(input)
  settlePending(reservation.ordinal)
  if (!canonicalChat) return { status: "unresolved" }

  const chatKey = guidAlias(canonicalChat.chatGuid)
  const lane = lanes.get(chatKey) ?? { highWater: 0, current: null }
  const sameGenerationRetry = reservation.ordinal === lane.highWater
    && options.allowSameGenerationRetry === true
    && lane.current === null
  const controller = new AbortController()
  const capability: InternalCapability = Object.freeze({
    ordinal: reservation.ordinal,
    chatKey,
    canonicalChat: Object.freeze(canonicalChat),
    signal: controller.signal,
    controller,
  })
  if (reservation.ordinal < lane.highWater || (reservation.ordinal === lane.highWater && !sameGenerationRetry)) {
    controller.abort(new Error("superseded"))
    return { status: "stale", capability }
  }

  lane.current?.controller.abort(new Error("superseded"))
  lane.highWater = reservation.ordinal
  lane.current = capability
  lanes.set(chatKey, lane)
  emitNervesEvent({
    component: "senses",
    event: "senses.bluebubbles_latest_turn_promoted",
    message: "promoted the latest process-local bluebubbles turn",
    meta: {
      chatKey,
      ordinal: reservation.ordinal,
      aliasCount: 1 + [...identifierBindings.values()].filter((binding) => binding === canonicalChat.chatGuid).length,
    },
  })
  return { status: "promoted", capability }
}

function internal(capability: BlueBubblesLatestTurnCapability): InternalCapability {
  return capability as InternalCapability
}

export function isCurrent(capability: BlueBubblesLatestTurnCapability): boolean {
  const lane = lanes.get(capability.chatKey)
  return lane?.current === capability && !capability.signal.aborted
}

function pendingIntersects(capability: InternalCapability, entry: PendingObservation): boolean {
  if (entry.reservation.ordinal <= capability.ordinal) return false
  return pendingIntersectsChat(entry, capability.chatKey, capability.canonicalChat.chatGuid)
}

function pendingIntersectsChat(entry: PendingObservation, chatKey: string, chatGuid: string): boolean {
  const hasGuidHint = [...entry.hints].some((hint) => hint.startsWith("guid:"))
  if (entry.hints.size === 0) return true
  for (const hint of entry.hints) {
    if (hint === chatKey) return true
    if (hint.startsWith("identifier:")) {
      const identifier = hint.slice("identifier:".length)
      const binding = identifierBindings.get(identifier)
      if (binding === chatGuid) return true
      // An identifier-only observation can repair into any GUID lane. Until
      // that relation is proved, it is a temporary global delivery fence—not
      // an active shared chat lane. A direct GUID hint keeps paired events
      // independently schedulable through that exact coordinate.
      if (!hasGuidHint && typeof binding !== "string") return true
    }
  }
  return false
}

export function observationSchedulingKeys(
  reservation: BlueBubblesObservationReservation,
): readonly string[] {
  const hints = reservationHints.get(reservation)
  if (!hints) throw new Error("bluebubbles_observation_reservation_unknown")
  const keys = new Set<string>()
  const hasGuidHint = [...hints].some((hint) => hint.startsWith("guid:"))
  if (hints.size === 0) keys.add(UNRESOLVED_SCHEDULING_KEY)
  for (const hint of hints) {
    if (hint.startsWith("identifier:")) {
      const identifier = hint.slice("identifier:".length)
      const binding = identifierBindings.get(identifier)
      keys.add(
        typeof binding === "string"
          ? guidAlias(binding)
          : hasGuidHint ? hint : UNRESOLVED_SCHEDULING_KEY,
      )
    } else {
      keys.add(hint)
    }
  }
  return Object.freeze([...keys])
}

/**
 * Resolves when every blocker settles or any signal aborts, whichever comes first.
 * Listeners are removed either way, so a long-lived fence holds no references.
 */
function untilSettledOrAborted(
  blockers: readonly PendingObservation[],
  signals: readonly AbortSignal[],
): Promise<void> {
  return new Promise<void>((resolve) => {
    const done = (): void => {
      for (const signal of signals) signal.removeEventListener("abort", done)
      resolve()
    }
    for (const signal of signals) signal.addEventListener("abort", done, { once: true })
    void Promise.all(blockers.map((entry) => entry.settled)).then(done)
  })
}

/**
 * Waits until no newer observation in this chat could still supersede the turn.
 * Resolves false once the turn is no longer current (superseded, cancelled or
 * timed out). Rejects with the reason when `signal` aborts, so a fence that is
 * never settled can never hold a turn past its deadline or shutdown.
 */
export async function awaitDeliveryAdmission(
  capability: BlueBubblesLatestTurnCapability,
  signal?: AbortSignal,
): Promise<boolean> {
  const value = internal(capability)
  const signals = signal ? [value.signal, signal] : [value.signal]
  while (isCurrent(value)) {
    signal?.throwIfAborted()
    const blockers = [...pending.values()].filter((entry) => pendingIntersects(value, entry))
    if (blockers.length === 0) return true
    await untilSettledOrAborted(blockers, signals)
  }
  return false
}

// Only an observation known to be in this chat holds it back. One without a route yet could be in any chat; it fences
// delivery, but waiting on it here would stall every chat for its whole capture and repair.
function provablyInChat(entry: PendingObservation, chatKey: string, chatGuid: string): boolean {
  for (const hint of entry.hints) {
    if (hint === chatKey) return true
    if (hint.startsWith("identifier:") && identifierBindings.get(hint.slice("identifier:".length)) === chatGuid) return true
  }
  return false
}

/**
 * Waits until every older observation that may belong to this chat has been promoted or settled, so a chat's messages
 * take the lane, and reach its session, in the order they arrived. A message that needs a slow repair (a link preview)
 * would otherwise lose the lane to the plain message after it and never reach the turn (Slugger, 2026-11-29). Only
 * live webhook arrivals are waited for: recovery handles a chat newest first, one at a time, and an observation parked
 * for recovery never holds newer ones back. Rejects with the reason when `signal` aborts.
 */
export async function awaitOlderObservations(
  reservation: BlueBubblesObservationReservation,
  input: BlueBubblesObservationHints,
  signal?: AbortSignal,
): Promise<void> {
  const canonicalChat = resolveCanonicalChat(input)
  if (!canonicalChat) return
  const chatKey = guidAlias(canonicalChat.chatGuid)
  const signals = signal ? [signal] : []
  for (;;) {
    signal?.throwIfAborted()
    const blockers = [...pending.values()].filter((entry) => (
      entry.reservation.ordinal < reservation.ordinal
      && entry.live === true
      && !entry.retained
      && provablyInChat(entry, chatKey, canonicalChat.chatGuid)
    ))
    if (blockers.length === 0) return
    emitNervesEvent({
      component: "senses",
      event: "senses.bluebubbles_older_observation_wait",
      message: "waiting for older messages in this chat before taking the lane",
      meta: { chatKey, ordinal: reservation.ordinal, olderCount: blockers.length },
    })
    await untilSettledOrAborted(blockers, signals)
  }
}

/** Every observation still pending, oldest first. The sense's ownership audit checks each has an owner. */
export function listPendingObservationsForAudit(): BlueBubblesObservationReservation[] {
  return [...pending.values()]
    .sort((left, right) => left.reservation.ordinal - right.reservation.ordinal)
    .map((entry) => entry.reservation)
}

export function isDeliveryAdmittedNow(
  capability: BlueBubblesLatestTurnCapability,
): boolean {
  const value = internal(capability)
  return isCurrent(value)
    && ![...pending.values()].some((entry) => pendingIntersects(value, entry))
}

export function cancel(capability: BlueBubblesLatestTurnCapability, reason = "cancelled"): void {
  const lane = lanes.get(capability.chatKey)
  if (lane?.current !== capability) return
  internal(capability).controller.abort(new Error(reason))
  lane.current = null
}

export function finish(capability: BlueBubblesLatestTurnCapability): void {
  const lane = lanes.get(capability.chatKey)
  if (lane?.current === capability) lane.current = null
}

export function __resetBlueBubblesLatestTurnsForTests(): void {
  for (const entry of pending.values()) entry.settle()
  pending.clear()
  lanes.clear()
  identifierBindings.clear()
  nextOrdinal = 0
}
