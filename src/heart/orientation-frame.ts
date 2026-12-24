import type OpenAI from "openai"
import { emitNervesEvent } from "../nerves/runtime"
import {
  extractVisibleTextFromAssistantToolCalls,
  type StructuredOutput,
  type StructuredOutputSourceEvent,
} from "./structured-output"

export type OrientationSignal = "correction_marker" | "terse_referent" | "structured_referent"

/**
 * How the current user "speech" reached us. `reaction` covers tapback-style
 * acknowledgements (iMessage Loved/Liked/Questioned, Teams reactions): the text is
 * synthesised by the sense from the *target* message, so it is not the human
 * composing a correction and must never arm a hold.
 */
export type OrientationSpeechKind = "utterance" | "reaction"

export interface OrientationReferent {
  kind: "ordered_list_item"
  label: string
  text: string
}

export type OrientationSourceAuthority = "presentation_only"

export type OrientationConversationKind = "one_to_one" | "group"

export interface OrientationSourceEvent {
  provider: string
  kind: string
  sourceEventType: string
  fromMe: boolean
}

export interface OrientationSourceActor {
  role: "observed_actor"
  provider: string
  externalId: string
  displayName: string | null
}

export interface OrientationSourceParticipant {
  role: "group_participant_only"
  provider: string
  externalId: string
  displayName: string | null
}

export interface OrientationSourceTarget {
  messageGuid: string
  authorship: "agent" | "non_agent_unknown" | "unknown"
}

/** Who handed the chat over and what they said, which names the person and says what was asked for them. */
export interface ChatHandedOver { by: string; words: string }

export type ReplyingToAuthor = "agent" | "person" | "other"

export interface OrientationSource {
  kind: string
  /** Prompt presentation only. Durable/tool authority remains outside the frame. */
  authority?: OrientationSourceAuthority
  conversationKind?: OrientationConversationKind
  event?: OrientationSourceEvent
  actor?: OrientationSourceActor
  participants?: OrientationSourceParticipant[]
  target?: OrientationSourceTarget
  lane?: string
  defaultReplyTarget?: string
  threadId?: string
  replyingToText?: string
  /** Who wrote the replied-to message, when the sense knows: the agent, the person replying, or someone else. */
  replyingToAuthor?: ReplyingToAuthor
  /** The owner handed this chat to someone, in these words: that person is likely the one writing. */
  handedOver?: ChatHandedOver
  repairNotice?: string
  routingHint?: string
  recentLanes?: Array<{ key: string; label: string; snippet: string }>
}

export type OrientationActionPolicy =
  | { mode: "normal" }
  | {
      mode: "correction_hold"
      reason: string
      blockedMutationKinds: string[]
      /** The correction marker that armed the hold, so the trigger is never a guess. */
      triggeredBy?: string
      /** Plain-language statement of what releases the hold, so it is never a silent wall. */
      clearedBy?: string
      /**
       * Set when the speaker is family (the agent's own people): the hold is guidance for reading the referent,
       * never a refusal, because their instruction is the authority to act. Relationship-scoped turns still enforce it.
       */
      advisory?: true
    }

export interface OrientationFrame {
  schemaVersion: 1
  channel: string
  currentUserSpeech: string[]
  priorAssistantReferents: OrientationReferent[]
  latestStructuredOutput?: StructuredOutput
  signals: OrientationSignal[]
  actionPolicy: OrientationActionPolicy
  source?: OrientationSource
  /** Only set when the turn was triggered by something other than a plain utterance. */
  speechKind?: OrientationSpeechKind
}

export const BACKGROUND_ONLY_INSTRUCTION = "Background only; do not execute."
export const EXPLICIT_PRIOR_WORK_RESUME_INSTRUCTION = "Prior work explicitly resumed by the current trigger."

export function priorWorkInstruction(resumePriorWork: boolean): string {
  return resumePriorWork
    ? EXPLICIT_PRIOR_WORK_RESUME_INSTRUCTION
    : BACKGROUND_ONLY_INSTRUCTION
}

/**
 * Put the prior-work authority label directly under a section heading when one
 * exists, otherwise before the surface. This keeps the label adjacent to the
 * exact stale-work surface it governs instead of relying on a distant prompt
 * preamble.
 */
export function labelPriorWorkSurface(surface: string, resumePriorWork: boolean): string {
  if (!surface) return ""
  const instruction = priorWorkInstruction(resumePriorWork)
  const inlineBoldHeading = /^(\*\*[^*]+:\*\*)\s+([\s\S]+)$/.exec(surface)
  if (inlineBoldHeading) {
    return `${inlineBoldHeading[1]}\n${instruction}\n${inlineBoldHeading[2]}`
  }
  const newlineIndex = surface.indexOf("\n")
  const firstLine = newlineIndex === -1 ? surface : surface.slice(0, newlineIndex)
  if (firstLine.startsWith("## ") || /^\*\*[^*]+:\*\*$/.test(firstLine)) {
    const remainder = newlineIndex === -1 ? "" : surface.slice(newlineIndex + 1)
    return [firstLine, instruction, remainder].filter((part) => part.length > 0).join("\n")
  }
  return `${instruction}\n${surface}`
}

export interface BuildOrientationFrameInput {
  channel: string
  messages: OpenAI.ChatCompletionMessageParam[]
  structuredOutputs?: StructuredOutput[]
  source?: OrientationSource
  speechKind?: OrientationSpeechKind
  /** The person speaking is family-trust, so a correction hold advises instead of refusing tools. */
  familySpeaker?: boolean
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

export function extractMessageText(message: OpenAI.ChatCompletionMessageParam | undefined): string {
  if (!message) return ""
  const content = message.content
  const toolText = message.role === "assistant"
    ? extractVisibleTextFromAssistantToolCalls((message as { tool_calls?: StructuredOutputSourceEvent["toolCalls"] }).tool_calls)
    : ""
  if (typeof content === "string") return [content, toolText].filter((part) => part.trim().length > 0).join("\n").trim()
  if (!Array.isArray(content)) return toolText.trim()

  const parts: string[] = []
  for (const part of content) {
    if (!isRecord(part)) continue
    const text = part.text
    if (typeof text === "string") {
      parts.push(text.trim())
    }
  }
  if (toolText) parts.push(toolText)
  return parts.filter(Boolean).join("\n").trim()
}

function currentUserMessagesFrom(messages: OpenAI.ChatCompletionMessageParam[]): {
  messages: OpenAI.ChatCompletionMessageParam[]
  firstIndex: number
} {
  const collected: OpenAI.ChatCompletionMessageParam[] = []
  let firstIndex = messages.length
  for (let index = messages.length - 1; index >= 0; index--) {
    const message = messages[index]
    if (message?.role !== "user") {
      if (collected.length > 0) break
      continue
    }
    collected.unshift(message)
    firstIndex = index
  }
  return { messages: collected, firstIndex }
}

function latestAssistantBefore(
  messages: OpenAI.ChatCompletionMessageParam[],
  beforeIndex: number,
): OpenAI.ChatCompletionMessageParam | undefined {
  for (let index = Math.min(beforeIndex - 1, messages.length - 1); index >= 0; index--) {
    const message = messages[index]
    if (message?.role === "assistant") return message
  }
  return undefined
}

export function extractOrderedListReferents(text: string): OrientationReferent[] {
  const referents: OrientationReferent[] = []
  for (const line of text.split(/\r?\n/)) {
    const match = line.match(/^\s*(\d+)[.)]\s+(.+?)\s*$/)
    if (!match) continue
    referents.push({
      kind: "ordered_list_item",
      label: match[1],
      text: match[2].trim(),
    })
    if (referents.length >= 12) break
  }
  return referents
}

/**
 * Returns the marker that fired, not just a boolean: when the hold blocks an action
 * the agent has to be able to see *which* word triggered it. In the 2026-07-27
 * incident it guessed wrong twice ("it's because of the word 'useful'") because the
 * block message named no trigger.
 */
function correctionMarkerIn(text: string): string | undefined {
  const phrase = /\b(hang on|wait|actually|not that|not this|wrong|misunderstood|you(?:'re| are) right|correct)\b/i.exec(text)
  if (phrase) return phrase[0].toLowerCase()
  return /^\s*no[\s,]/i.test(text) ? "no" : undefined
}

function isTerseReferent(text: string): boolean {
  const normalized = text.trim().toLowerCase().replace(/[.!?]+$/g, "")
  return /^(same|correct|exactly|yes|no|that one|this one|the first one|the second one|the third one|first|second|third|option \d+|number \d+|item \d+|\d+)$/.test(normalized)
}

function hasNumericStructuredReferent(text: string): boolean {
  return /\b(?:number|item|option|#)\s*\d+\b/i.test(text) || /^\s*\d+\b/.test(text.trim())
}

function latestStructuredOutputFrom(outputs: StructuredOutput[] | undefined): StructuredOutput | undefined {
  if (!outputs || outputs.length === 0) return undefined
  return outputs.at(-1)
}

function shouldAttachStructuredOutput(combinedSpeech: string, signals: OrientationSignal[]): boolean {
  if (hasNumericStructuredReferent(combinedSpeech)) return true
  return signals.some((signal) => signal === "terse_referent" || signal === "correction_marker")
}

function deriveSignals(
  currentUserSpeech: string[],
  priorAssistantReferents: OrientationReferent[],
  latestStructuredOutput: StructuredOutput | undefined,
  speechKind: OrientationSpeechKind,
): OrientationSignal[] {
  const combined = currentUserSpeech.join("\n").trim()
  // A reaction is an acknowledgement of an existing message, not new speech. Its
  // text is synthesised by the sense from the message being reacted to, so scanning
  // it would read the *quoted* message's words as the human's correction — and a
  // positive tapback is approval, which must never gate outbound work.
  if (!combined || speechKind === "reaction") return []

  const signals: OrientationSignal[] = []
  if (correctionMarkerIn(combined)) signals.push("correction_marker")
  if (priorAssistantReferents.length > 0 && isTerseReferent(combined)) signals.push("terse_referent")
  if (latestStructuredOutput && hasNumericStructuredReferent(combined)) signals.push("structured_referent")
  return [...new Set(signals)]
}

/**
 * The hold exists for corrections that are terse or ambiguous ("no, not that one").
 * A correction word buried in a long, self-contained instruction is neither: on
 * 2026-07-27 the word "actually" — in "Do NOT claim a hotel has AC unless you
 * actually saw evidence" — armed the hold inside a 195-word directive that had zero
 * prior referents and no structured output, and blocked five consecutive
 * `send_message` calls. The same directive was what authorised the send, and with
 * nothing to disambiguate the remedy the block named could not be performed.
 */
const TERSE_CORRECTION_MAX_WORDS = 12

const CORRECTION_HOLD_CLEARED_BY =
  "Resolve the referent (orientation_get lists the candidates) or restate the request as a standalone, correction-free instruction. The policy is recomputed from each user turn, so it never carries past this turn."

const CORRECTION_HOLD_ADVISORY =
  "Advisory only: tools are not blocked. Read the referent first (orientation_get lists the candidates); if the request is clear, do it now without asking for confirmation. Ask only when two readings would lead to different actions."

function countWords(text: string): number {
  return text.trim().split(/\s+/).filter(Boolean).length
}

function correctionMarkerArmsHold(
  combinedSpeech: string,
  priorAssistantReferents: OrientationReferent[],
  latestStructuredOutput: StructuredOutput | undefined,
): boolean {
  if (countWords(combinedSpeech) <= TERSE_CORRECTION_MAX_WORDS) return true
  // Long speech still holds when there is something concrete to disambiguate.
  return priorAssistantReferents.length > 0 || Boolean(latestStructuredOutput)
}

function deriveActionPolicy(
  signals: OrientationSignal[],
  combinedSpeech: string,
  priorAssistantReferents: OrientationReferent[],
  latestStructuredOutput: StructuredOutput | undefined,
  familySpeaker: boolean,
): OrientationActionPolicy {
  const holdSignals = signals.filter((signal) => signal !== "correction_marker"
    || correctionMarkerArmsHold(combinedSpeech, priorAssistantReferents, latestStructuredOutput))
  if (holdSignals.length === 0) return { mode: "normal" }
  const triggeredBy = holdSignals.includes("correction_marker")
    ? correctionMarkerIn(combinedSpeech)
    : undefined
  return {
    mode: "correction_hold",
    reason: holdSignals.includes("terse_referent")
      ? "Current user speech appears referent-dependent; inspect orientation before mutating durable state."
      : "Current user speech appears to correct or revise prior understanding; inspect orientation before mutating durable state.",
    blockedMutationKinds: ["durable_state_write", "external_side_effect"],
    ...(triggeredBy ? { triggeredBy } : {}),
    clearedBy: familySpeaker ? CORRECTION_HOLD_ADVISORY : CORRECTION_HOLD_CLEARED_BY,
    ...(familySpeaker ? { advisory: true as const } : {}),
  }
}

/**
 * Family trust belongs to the speaker, not to whichever sense built the frame. BlueBubbles builds its own
 * richer frame, which skipped the family flag: on 2026-11-22 Ari's "452841 - go!" over iMessage armed a
 * blocking hold and his Apple ID code was never typed. The pipeline applies this to every frame.
 */
export function withSpeakerTrust(frame: OrientationFrame, familySpeaker: boolean): OrientationFrame {
  const policy = frame.actionPolicy
  if (!familySpeaker || policy.mode !== "correction_hold" || policy.advisory) return frame
  return { ...frame, actionPolicy: { ...policy, clearedBy: CORRECTION_HOLD_ADVISORY, advisory: true } }
}

// A reply names the message it answers. The sense stamps that message's text on the
// user message, so "yes" binds to what was replied to, not to the latest thing said.
// The author says whose words they were; a person can quote their own earlier message.
export function stampReplyingToText(message: OpenAI.ChatCompletionMessageParam, text: string, author?: ReplyingToAuthor): void {
  const record = message as unknown as Record<string, unknown>
  record._replyingToText = text
  if (author) record._replyingToAuthor = author
}

function replyingToOf(message: OpenAI.ChatCompletionMessageParam): { text: string; author?: ReplyingToAuthor } | undefined {
  const record = message as unknown as Record<string, unknown>
  const text = record._replyingToText
  if (typeof text !== "string" || !text.trim()) return undefined
  const author = record._replyingToAuthor
  return author === "agent" || author === "person" || author === "other" ? { text: text.trim(), author } : { text: text.trim() }
}

/** Like a reply's quote, a handoff travels on the user message, so whichever builder makes the frame shows it. */
export function stampHandedOver(message: OpenAI.ChatCompletionMessageParam, handedOver: ChatHandedOver): void {
  (message as unknown as Record<string, unknown>)._handedOver = handedOver
}

function handedOverOf(message: OpenAI.ChatCompletionMessageParam | undefined): ChatHandedOver | undefined {
  return (message as unknown as { _handedOver?: ChatHandedOver } | undefined)?._handedOver
}

const REPLYING_TO_LABEL: Record<ReplyingToAuthor, string> = {
  agent: " (your message)",
  person: " (their own earlier message)",
  other: " (someone else's message)",
}

export function buildOrientationFrame(input: BuildOrientationFrameInput): OrientationFrame {
  // Current speech is every user message since the last reply: a burst of texts is all of what they said.
  const derivedCurrent = currentUserMessagesFrom(input.messages)
  const currentUserSpeech = derivedCurrent.messages
    .map((message) => extractMessageText(message))
    .filter((text) => text.length > 0)
  // What they replied to is the newest message's: an earlier unanswered message's reply must not stand in for it.
  const newestCurrent = derivedCurrent.messages.at(-1)
  const replyingTo = newestCurrent ? replyingToOf(newestCurrent) : undefined
  const previousAssistant = latestAssistantBefore(input.messages, derivedCurrent.firstIndex)
  // Only the agent's own message holds the list a "the second one" points into.
  const replyListText = replyingTo && (replyingTo.author ?? "agent") === "agent" ? replyingTo.text : undefined
  const priorAssistantReferents = extractOrderedListReferents(replyListText ?? extractMessageText(previousAssistant))
  const quotedSource = replyingTo && !input.source?.replyingToText
    ? { kind: input.channel, ...input.source, replyingToText: replyingTo.text, ...(replyingTo.author ? { replyingToAuthor: replyingTo.author } : {}) }
    : input.source
  const handedOver = handedOverOf(newestCurrent)
  const source = handedOver ? { kind: input.channel, ...quotedSource, handedOver } : quotedSource
  const candidateStructuredOutput = latestStructuredOutputFrom(input.structuredOutputs)
  const speechKind = input.speechKind ?? "utterance"
  const signals = deriveSignals(currentUserSpeech, priorAssistantReferents, candidateStructuredOutput, speechKind)
  const combinedSpeech = currentUserSpeech.join("\n").trim()
  const latestStructuredOutput = candidateStructuredOutput && shouldAttachStructuredOutput(combinedSpeech, signals)
    ? candidateStructuredOutput
    : undefined
  const actionPolicy = deriveActionPolicy(
    signals,
    combinedSpeech,
    priorAssistantReferents,
    candidateStructuredOutput,
    input.familySpeaker === true,
  )

  const frame: OrientationFrame = {
    schemaVersion: 1,
    channel: input.channel,
    currentUserSpeech,
    priorAssistantReferents,
    ...(latestStructuredOutput ? { latestStructuredOutput } : {}),
    signals,
    actionPolicy,
    ...(source ? { source } : {}),
    ...(speechKind === "utterance" ? {} : { speechKind }),
  }

  emitNervesEvent({
    component: "engine",
    event: "orientation.frame_built",
    message: "orientation frame built",
    meta: {
      channel: input.channel,
      signalCount: signals.length,
      referentCount: priorAssistantReferents.length,
      structuredOutput: latestStructuredOutput?.id ?? null,
      policy: actionPolicy.mode,
    },
  })

  if (actionPolicy.mode === "correction_hold") {
    // Distinct + greppable: a hold that blocks an explicitly requested action must
    // leave a trace naming what it blocks and what releases it.
    emitNervesEvent({
      level: "warn",
      component: "engine",
      event: "orientation.correction_hold_armed",
      message: "orientation correction hold armed",
      meta: {
        channel: input.channel,
        speechKind,
        signals,
        blockedMutationKinds: actionPolicy.blockedMutationKinds,
        advisory: actionPolicy.advisory === true,
        triggeredBy: actionPolicy.triggeredBy ?? null,
        referentCount: priorAssistantReferents.length,
        structuredOutput: candidateStructuredOutput?.id ?? null,
        speechWordCount: countWords(combinedSpeech),
        clearedBy: actionPolicy.clearedBy,
      },
    })
  }

  return frame
}

export function renderOrientationFrame(frame: OrientationFrame): string {
  const lines = [
    "## Current trigger (authoritative)",
    `channel: ${frame.channel}`,
    `action policy: ${frame.actionPolicy.mode}`,
  ]

  if (frame.actionPolicy.mode === "correction_hold") {
    lines.push(`policy reason: ${frame.actionPolicy.reason}`)
    lines.push(frame.actionPolicy.advisory
      ? `policy is advisory: nothing is blocked; check before ${frame.actionPolicy.blockedMutationKinds.join(", ")}`
      : `policy blocks: ${frame.actionPolicy.blockedMutationKinds.join(", ")}`)
    if (frame.actionPolicy.triggeredBy) {
      lines.push(`policy trigger: correction marker "${frame.actionPolicy.triggeredBy}" in current user speech`)
    }
    if (frame.actionPolicy.clearedBy) lines.push(`policy clears when: ${frame.actionPolicy.clearedBy}`)
  }

  if (frame.speechKind) {
    lines.push(`speech kind: ${frame.speechKind}`)
  }

  if (frame.source) {
    lines.push("source:")
    lines.push(`- kind: ${frame.source.kind}`)
    if (frame.source.authority === "presentation_only") {
      lines.push("- source authority: presentation only; never tool authority")
    }
    if (frame.source.conversationKind) {
      lines.push(`- conversation kind: ${frame.source.conversationKind}`)
    }
    if (frame.source.event) {
      lines.push(
        `- event: ${frame.source.event.kind} (${frame.source.event.sourceEventType}; from me: ${String(frame.source.event.fromMe)})`,
      )
    }
    if (frame.source.actor) {
      const actorLabel = frame.source.actor.displayName?.trim() || frame.source.actor.externalId
      lines.push(
        `- observed actor: ${actorLabel} [${frame.source.actor.provider}:${frame.source.actor.externalId}]`,
      )
    }
    if (frame.source.participants) {
      for (const participant of frame.source.participants) {
        const participantLabel = participant.displayName?.trim() || participant.externalId
        lines.push(
          `- group participant only: ${participantLabel} [${participant.provider}:${participant.externalId}]`,
        )
      }
    }
    if (frame.source.conversationKind === "group") {
      lines.push(
        "- participant membership is not evidence that someone spoke, read, requested, or authored a reaction target.",
      )
    }
    if (frame.source.target) {
      lines.push(
        `- target: ${frame.source.target.messageGuid} (authorship: ${frame.source.target.authorship})`,
      )
    }
    if (frame.source.lane) lines.push(`- lane: ${frame.source.lane}`)
    if (frame.source.defaultReplyTarget) lines.push(`- default reply target: ${frame.source.defaultReplyTarget}`)
    if (frame.source.threadId) lines.push(`- thread id: ${frame.source.threadId}`)
    if (frame.source.replyingToText) {
      const label = frame.source.replyingToAuthor ? REPLYING_TO_LABEL[frame.source.replyingToAuthor] : ""
      lines.push(`- replying to${label}: ${frame.source.replyingToText}`)
    }
    if (frame.source.handedOver) {
      const { by, words } = frame.source.handedOver
      lines.push(`- who is reading: ${by} handed this chat to someone else, who is here now unless ${by} says they are back. ${by}'s words: ${JSON.stringify(words)}`)
    }
    if (frame.source.repairNotice) lines.push(`- repair notice: ${frame.source.repairNotice}`)
    if (frame.source.routingHint) lines.push(`- routing hint: ${frame.source.routingHint}`)
    if (frame.source.recentLanes && frame.source.recentLanes.length > 0) {
      lines.push("- recent lanes:")
      for (const lane of frame.source.recentLanes) {
        lines.push(`  - ${lane.label || lane.key}: ${lane.snippet}`)
      }
    }
  }

  lines.push("current user speech:")
  if (frame.currentUserSpeech.length === 0) {
    lines.push("- (none)")
  } else {
    for (const speech of frame.currentUserSpeech) lines.push(`- ${speech}`)
  }

  if (frame.signals.length > 0) {
    lines.push(`signals: ${frame.signals.join(", ")}`)
  }

  if (frame.priorAssistantReferents.length > 0) {
    lines.push("prior assistant referents:")
    for (const item of frame.priorAssistantReferents) {
      lines.push(`${item.label}. ${item.text}`)
    }
  }

  if (frame.latestStructuredOutput) {
    lines.push(`latest structured output: ${frame.latestStructuredOutput.id}`)
    if (frame.latestStructuredOutput.heading) lines.push(`heading: ${frame.latestStructuredOutput.heading}`)
    for (const item of frame.latestStructuredOutput.items) {
      lines.push(`${item.label}. ${item.text}`)
    }
  }

  return lines.join("\n")
}
