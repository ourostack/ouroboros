import { describe, expect, it } from "vitest"
import type OpenAI from "openai"
import { registerGlobalLogSink } from "../../nerves"
import { a003Event, a003RetainedHistoryEnvelope } from "../fixtures/a003-session"
import { parseSessionEnvelope, projectProviderMessages } from "../../heart/session-events"
import {
  buildOrientationFrame,
  extractMessageText,
  labelPriorWorkSurface,
  priorWorkInstruction,
  renderOrientationFrame,
  stampReplyingToText,
  withSpeakerTrust,
} from "../../heart/orientation-frame"

describe("orientation frame", () => {
  it.each([
    { name: "older selected output", eventIds: ["evt-000002"], trimmed: true, outputs: ["evt-000002"], referent: "evt-000002" },
    { name: "newer selected output", eventIds: ["evt-000008"], trimmed: true, outputs: ["evt-000008"], referent: "evt-000008" },
    { name: "intentional empty window", eventIds: [], trimmed: true, outputs: [], referent: undefined },
    { name: "legacy empty window", eventIds: [], trimmed: false, outputs: ["evt-000002", "evt-000008"], referent: "evt-000008" },
  ])("D006 uses only the $name from retained native history as an active referent", ({ eventIds, trimmed, outputs, referent }) => {
    const raw = a003RetainedHistoryEnvelope()
    raw.events.push(a003Event(8, "assistant", "New choices:\n1. Current\n2. Fresh"))
    raw.projection = { ...raw.projection, eventIds, trimmed }
    const parsed = parseSessionEnvelope(raw)!
    const frame = buildOrientationFrame({
      channel: "mcp",
      messages: [...projectProviderMessages(parsed), { role: "user", content: "number 2" }],
      structuredOutputs: parsed.structuredOutputs,
    })
    expect(parsed.events).toEqual(raw.events)
    expect(parsed.structuredOutputs?.map((output) => output.sourceEventId)).toEqual(outputs)
    expect(frame.latestStructuredOutput?.sourceEventId).toBe(referent)
    expect(frame.actionPolicy.mode).toBe(referent ? "correction_hold" : "normal")
    if (!referent) expect(renderOrientationFrame(frame)).not.toContain("Older choices")
  })

  it("separates current user speech from prior assistant referents", () => {
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "system prompt" },
      {
        role: "assistant",
        content: "I see three directions:\n1. Safe but too small.\n2) Better substrate.\n3. Wild research moonshot.",
      },
      { role: "user", content: "same" },
    ]

    const frame = buildOrientationFrame({ channel: "bluebubbles", messages })

    expect(frame.currentUserSpeech).toEqual(["same"])
    expect(frame.priorAssistantReferents).toEqual([
      { kind: "ordered_list_item", label: "1", text: "Safe but too small." },
      { kind: "ordered_list_item", label: "2", text: "Better substrate." },
      { kind: "ordered_list_item", label: "3", text: "Wild research moonshot." },
    ])
    expect(frame.signals).toEqual(expect.arrayContaining(["terse_referent"]))
    expect(frame.actionPolicy).toMatchObject({
      mode: "correction_hold",
      reason: "Current user speech appears referent-dependent; inspect orientation before mutating durable state.",
    })
  })

  it("extracts text from multimodal current user messages and ignores non-text parts", () => {
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "assistant", content: "What changed?" },
      {
        role: "user",
        content: [
          { type: "text", text: "hang on, not that one" },
          { type: "image_url", image_url: { url: "file:///tmp/example.png" } },
        ],
      },
    ]

    const frame = buildOrientationFrame({ channel: "cli", messages })

    expect(frame.currentUserSpeech).toEqual(["hang on, not that one"])
    expect(frame.signals).toEqual(expect.arrayContaining(["correction_marker"]))
    expect(frame.actionPolicy.mode).toBe("correction_hold")
  })

  it("extracts empty text from absent or non-text content", () => {
    expect(extractMessageText(undefined)).toBe("")
    expect(extractMessageText({ role: "user", content: null } as any)).toBe("")
  })

  it("skips malformed multimodal parts while preserving text parts", () => {
    expect(extractMessageText({
      role: "user",
      content: [
        "not a content object",
        { type: "text", text: "keep this" },
      ],
    } as any)).toBe("keep this")
  })

  it("adds visible delivery tool text after multimodal assistant content", () => {
    expect(extractMessageText({
      role: "assistant",
      content: [
        { type: "text", text: "visible content" },
      ],
      tool_calls: [
        {
          id: "call-settle",
          type: "function",
          function: {
            name: "settle",
            arguments: JSON.stringify({ answer: "visible settle answer" }),
          },
        },
      ],
    } as any)).toBe("visible content\nvisible settle answer")
  })

  it("makes a family speaker's correction hold advisory, never a refusal", () => {
    // 2026-11-10: Ari's "no i want that fix for borja done" armed a hold that refused the send he asked for.
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "assistant", content: "Babysitter is on it." },
      { role: "user", content: "no i want that fix for borja done" },
    ]
    const family = buildOrientationFrame({ channel: "teams", messages, familySpeaker: true })
    expect(family.actionPolicy).toMatchObject({ mode: "correction_hold", advisory: true, triggeredBy: "no" })
    const rendered = renderOrientationFrame(family)
    expect(rendered).toContain("policy is advisory: nothing is blocked")
    expect(rendered).toContain("do it now without asking for confirmation")
    expect(rendered).not.toContain("policy blocks:")

    const other = buildOrientationFrame({ channel: "teams", messages })
    expect(other.actionPolicy).toMatchObject({ mode: "correction_hold" })
    expect(other.actionPolicy).not.toHaveProperty("advisory")
    expect(renderOrientationFrame(other)).toContain("policy blocks: durable_state_write, external_side_effect")
  })

  it("applies family trust to a frame built anywhere, leaving every other frame untouched", () => {
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "assistant", content: "Babysitter is on it." },
      { role: "user", content: "no i want that fix for borja done" },
    ]
    const held = buildOrientationFrame({ channel: "bluebubbles", messages })
    const family = withSpeakerTrust(held, true)
    expect(family.actionPolicy).toMatchObject({ mode: "correction_hold", advisory: true })
    expect(renderOrientationFrame(family)).toContain("do it now without asking for confirmation")
    expect(withSpeakerTrust(held, false)).toBe(held)
    expect(withSpeakerTrust(family, true)).toBe(family)
    const normal = buildOrientationFrame({ channel: "bluebubbles", messages: [{ role: "user", content: "what's the weather like in Lisbon this weekend for a walk?" }] })
    expect(withSpeakerTrust(normal, true)).toBe(normal)
  })

  it("keeps ordinary turns in normal action policy", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: "I can do that." },
        { role: "user", content: "please run the tests" },
      ],
    })

    expect(frame.signals).toEqual([])
    expect(frame.actionPolicy).toEqual({ mode: "normal" })
  })

  it("does not treat exact-output wording as a correction by itself", () => {
    const frame = buildOrientationFrame({
      channel: "mcp",
      messages: [
        { role: "user", content: "Think privately, then return exactly one concise sentence with marker AX_LIVE_A." },
      ],
    })

    expect(frame.signals).toEqual([])
    expect(frame.actionPolicy).toEqual({ mode: "normal" })
  })

  it("surfaces the latest structured output for numeric correction referents", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: null, tool_calls: [] } as any,
        { role: "tool", content: "(delivered)", tool_call_id: "call-1" } as any,
        { role: "user", content: "no, number 4 will be sorted" },
      ],
      structuredOutputs: [
        {
          schemaVersion: 1,
          id: "structured-evt-000010-1",
          kind: "ordered_list",
          sourceEventId: "evt-000010",
          recordedAt: "2026-05-19T16:12:41.000Z",
          heading: "Gaps:",
          items: [
            { label: "1", text: "Zurich to Basel" },
            { label: "2", text: "Basel to Lugano" },
            { label: "3", text: "Lugano to Milan" },
            { label: "4", text: "La Villa to MXP" },
          ],
        },
      ],
    })

    expect(frame.signals).toEqual(expect.arrayContaining(["correction_marker", "structured_referent"]))
    expect(frame.latestStructuredOutput).toMatchObject({
      id: "structured-evt-000010-1",
      heading: "Gaps:",
      items: [
        { label: "1", text: "Zurich to Basel" },
        { label: "2", text: "Basel to Lugano" },
        { label: "3", text: "Lugano to Milan" },
        { label: "4", text: "La Villa to MXP" },
      ],
    })
    expect(frame.actionPolicy.mode).toBe("correction_hold")
  })

  it("does not invent a structured referent when no structured output exists", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "user", content: "number 4" },
      ],
      structuredOutputs: [],
    })

    expect(frame.latestStructuredOutput).toBeUndefined()
    expect(frame.signals).not.toContain("structured_referent")
    expect(frame.actionPolicy).toEqual({ mode: "normal" })
  })

  it("attaches structured output for non-numeric correction turns", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "user", content: "hang on, that should be different" },
      ],
      structuredOutputs: [
        {
          schemaVersion: 1,
          id: "structured-evt-correction-1",
          kind: "ordered_list",
          sourceEventId: "evt-correction",
          recordedAt: "2026-05-19T16:12:41.000Z",
          items: [
            { label: "1", text: "Small" },
            { label: "2", text: "Real substrate" },
          ],
        },
      ],
    })

    expect(frame.signals).toContain("correction_marker")
    expect(frame.latestStructuredOutput?.id).toBe("structured-evt-correction-1")
    expect(frame.actionPolicy.mode).toBe("correction_hold")
  })

  it("leaves structured output detached for ordinary turns", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "user", content: "please keep going" },
      ],
      structuredOutputs: [
        {
          schemaVersion: 1,
          id: "structured-evt-ordinary-1",
          kind: "ordered_list",
          sourceEventId: "evt-ordinary",
          recordedAt: "2026-05-19T16:12:41.000Z",
          items: [
            { label: "1", text: "Small" },
            { label: "2", text: "Real substrate" },
          ],
        },
      ],
    })

    expect(frame.signals).toEqual([])
    expect(frame.latestStructuredOutput).toBeUndefined()
    expect(frame.actionPolicy).toEqual({ mode: "normal" })
  })

  it("extracts prior assistant referents from settle tool-call answers", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        {
          role: "assistant",
          content: null,
          tool_calls: [
            {
              id: "call-settle",
              type: "function",
              function: {
                name: "settle",
                arguments: JSON.stringify({
                  answer: "Options:\n1. Keep current config\n2. Switch outward lane",
                }),
              },
            },
          ],
        } as any,
        { role: "tool", content: "(delivered)", tool_call_id: "call-settle" } as any,
        { role: "user", content: "number 2" },
      ],
    })

    expect(frame.priorAssistantReferents).toEqual([
      { kind: "ordered_list_item", label: "1", text: "Keep current config" },
      { kind: "ordered_list_item", label: "2", text: "Switch outward lane" },
    ])
    expect(frame.signals).toContain("terse_referent")
  })

  it("handles a user-only turn without inventing prior referents", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "user", content: "please keep going" },
      ],
    })

    expect(frame.currentUserSpeech).toEqual(["please keep going"])
    expect(frame.priorAssistantReferents).toEqual([])
    expect(frame.actionPolicy).toEqual({ mode: "normal" })
  })

  it("caps prior assistant referents at twelve ordered list entries", () => {
    const assistantList = Array.from({ length: 13 }, (_, index) => `${index + 1}. option ${index + 1}`).join("\n")

    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: assistantList },
        { role: "user", content: "12" },
      ],
    })

    expect(frame.priorAssistantReferents).toHaveLength(12)
    expect(frame.priorAssistantReferents.at(-1)).toMatchObject({ label: "12", text: "option 12" })
  })

  it("reads every message since the last reply as current speech, each on its own", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      messages: [
        { role: "assistant", content: "1. Keep minimax\n2. Switch to codex" },
        { role: "user", content: "next piece of jewelry on my wishlist: small size" },
        { role: "user", content: "https://izakov.diamonds/collections/chai\n[link preview attached]" },
        { role: "user", content: "^from rach :) have a good spot to note this?" },
      ],
    })

    expect(frame.currentUserSpeech).toEqual([
      "next piece of jewelry on my wishlist: small size",
      "https://izakov.diamonds/collections/chai\n[link preview attached]",
      "^from rach :) have a good spot to note this?",
    ])
    expect(frame.priorAssistantReferents).toHaveLength(2)
  })

  it("takes what they replied to from the newest message, not an earlier unanswered one", () => {
    const earlier: any = { role: "user", content: "the second one" }
    stampReplyingToText(earlier, "1. Zurich\n2. Basel", "agent")
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      messages: [{ role: "assistant", content: "1. Keep minimax\n2. Switch to codex" }, earlier, { role: "user", content: "also, lunch?" }],
    })

    expect(frame.currentUserSpeech).toEqual(["the second one", "also, lunch?"])
    expect(frame.source?.replyingToText).toBeUndefined()
    expect(frame.priorAssistantReferents.map((referent) => referent.text)).toEqual(["Keep minimax", "Switch to codex"])
  })

  it("renders empty speech and recent lane summaries for orientation-only turns", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      messages: [
        { role: "assistant", content: "waiting" },
      ],
      source: {
        kind: "bluebubbles",
        recentLanes: [
          { key: "top_level", label: "", snippet: "latest top-level turn" },
          { key: "thread:THREAD-1", label: "thread:THREAD-1", snippet: "latest thread turn" },
        ],
      },
    })

    const rendered = renderOrientationFrame(frame)

    expect(frame.currentUserSpeech).toEqual([])
    expect(rendered).toContain("- (none)")
    expect(rendered).toContain("- recent lanes:")
    expect(rendered).toContain("  - top_level: latest top-level turn")
    expect(rendered).toContain("  - thread:THREAD-1: latest thread turn")
  })

  it("renders a compact queryable frame", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      messages: [
        { role: "assistant", content: "1. Minimax\n2. OpenAI Codex" },
        { role: "user", content: "correct" },
      ],
      source: {
        kind: "bluebubbles",
        lane: "thread",
        defaultReplyTarget: "current_lane",
        threadId: "THREAD-1",
        replyingToText: "the message being corrected",
        repairNotice: "repair kept the attachment visible",
        routingHint: "choose the lane before replying",
      },
    })

    const rendered = renderOrientationFrame(frame)

    expect(rendered).toContain("## Current trigger (authoritative)")
    expect(rendered).toContain("channel: bluebubbles")
    expect(rendered).toContain("action policy: correction_hold")
    expect(rendered).toContain("current user speech:")
    expect(rendered).toContain("- correct")
    expect(rendered).toContain("prior assistant referents:")
    expect(rendered).toContain("1. Minimax")
    expect(rendered).toContain("source:")
    expect(rendered).toContain("lane: thread")
    expect(rendered).toContain("replying to: the message being corrected")
    expect(rendered).toContain("repair notice: repair kept the attachment visible")
    expect(rendered).toContain("routing hint: choose the lane before replying")
  })

  it("renders an observed group actor separately from membership-only participants", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      messages: [
        { role: "user", content: "Ari: please end the report" },
      ],
      source: {
        kind: "bluebubbles",
        authority: "presentation_only",
        conversationKind: "group",
        event: {
          provider: "bluebubbles",
          kind: "message",
          sourceEventType: "new-message",
          fromMe: false,
        },
        actor: {
          role: "observed_actor",
          provider: "imessage-handle",
          externalId: "ari@example.test",
          displayName: "Ari",
        },
        participants: [
          {
            role: "group_participant_only",
            provider: "imessage-handle",
            externalId: "sam@example.test",
            displayName: "Sam",
          },
        ],
      },
    })

    const rendered = renderOrientationFrame(frame)

    expect(frame.source).toMatchObject({ authority: "presentation_only" })
    expect(rendered).toContain("source authority: presentation only; never tool authority")
    expect(rendered).toContain("event: message (new-message; from me: false)")
    expect(rendered).toContain("observed actor: Ari [imessage-handle:ari@example.test]")
    expect(rendered).toContain("group participant only: Sam [imessage-handle:sam@example.test]")
    expect(rendered).toContain(
      "participant membership is not evidence that someone spoke, read, requested, or authored a reaction target.",
    )
    expect(rendered).not.toContain("Sam spoke")
    expect(rendered).not.toContain("Sam read")
    expect(rendered).not.toContain("Sam requested")
  })

  it("distinguishes a reaction trigger and its non-agent unknown target from an utterance", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      messages: [
        { role: "user", content: "Ari questioned their message: \"status update\"" },
      ],
      speechKind: "reaction",
      source: {
        kind: "bluebubbles",
        authority: "presentation_only",
        conversationKind: "group",
        event: {
          provider: "bluebubbles",
          kind: "reaction",
          sourceEventType: "updated-message",
          fromMe: false,
        },
        actor: {
          role: "observed_actor",
          provider: "imessage-handle",
          externalId: "ari@example.test",
          displayName: "Ari",
        },
        participants: [
          {
            role: "group_participant_only",
            provider: "imessage-handle",
            externalId: "sam@example.test",
            displayName: "Sam",
          },
        ],
        target: {
          messageGuid: "synthetic-target-guid",
          authorship: "non_agent_unknown",
        },
      },
    })

    const rendered = renderOrientationFrame(frame)

    expect(frame.speechKind).toBe("reaction")
    expect(frame.signals).toEqual([])
    expect(rendered).toContain("speech kind: reaction")
    expect(rendered).toContain("event: reaction (updated-message; from me: false)")
    expect(rendered).toContain("target: synthetic-target-guid (authorship: non_agent_unknown)")
    expect(rendered).not.toContain("target author: Sam")
  })

  it("uses observed external identities when presentation labels are absent or blank", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      messages: [{ role: "user", content: "request" }],
      source: {
        kind: "bluebubbles",
        authority: "presentation_only",
        conversationKind: "group",
        event: {
          provider: "bluebubbles",
          kind: "message",
          sourceEventType: "new-message",
          fromMe: false,
        },
        actor: {
          role: "observed_actor",
          provider: "imessage-handle",
          externalId: "actor@example.test",
          displayName: null,
        },
        participants: [{
          role: "group_participant_only",
          provider: "imessage-handle",
          externalId: "participant@example.test",
          displayName: "   ",
        }],
      },
    })

    const rendered = renderOrientationFrame(frame)

    expect(rendered).toContain(
      "observed actor: actor@example.test [imessage-handle:actor@example.test]",
    )
    expect(rendered).toContain(
      "group participant only: participant@example.test [imessage-handle:participant@example.test]",
    )
  })

  it("renders latest structured output when attached", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "user", content: "number 2" },
      ],
      structuredOutputs: [
        {
          schemaVersion: 1,
          id: "structured-evt-000020-1",
          kind: "ordered_list",
          sourceEventId: "evt-000020",
          recordedAt: "2026-05-19T16:12:41.000Z",
          heading: "Directions:",
          items: [
            { label: "1", text: "Small" },
            { label: "2", text: "Real substrate" },
          ],
        },
      ],
    })

    const rendered = renderOrientationFrame(frame)

    expect(rendered).toContain("latest structured output: structured-evt-000020-1")
    expect(rendered).toContain("heading: Directions:")
    expect(rendered).toContain("2. Real substrate")
  })

  it("renders latest structured output without inventing a heading", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "user", content: "number 2" },
      ],
      structuredOutputs: [
        {
          schemaVersion: 1,
          id: "structured-evt-no-heading-1",
          kind: "ordered_list",
          sourceEventId: "evt-no-heading",
          recordedAt: "2026-05-19T16:12:41.000Z",
          items: [
            { label: "1", text: "Small" },
            { label: "2", text: "Real substrate" },
          ],
        },
      ],
    })

    const rendered = renderOrientationFrame(frame)

    expect(rendered).toContain("latest structured output: structured-evt-no-heading-1")
    expect(rendered).not.toContain("heading:")
    expect(rendered).toContain("2. Real substrate")
  })

  // ── Regression: 2026-07-27 send block ───────────────────────────────────
  // Verbatim from the incident frame (channel mcp, 195 words, 0 referents, no
  // structured output). The only correction match was "actually", in "unless you
  // actually saw evidence" — inside the very instruction that authorised the send.
  // It armed correction_hold and blocked send_message five times with nothing to
  // disambiguate, so the remedy the block named could not be performed.
  const julyIncidentSpeech = [
    "That's genuinely useful — and it changes the picture: the 5 hotel confirmations predate the outage, so you have what you need to answer Ari's actual question. Do that now, please.",
    "",
    'Ari asked on 2026-07-21: "sanity checking that all hotels i booked for my upcoming travel have ac - can you confirm?" Open each of the confirmations you just listed (Ruby Mimi Zurich, Hotel Marthof Basel, LUGANODANTE Lugano, La Villa Mombaruzzo, The Grafton Hotel Dublin) and check specifically for air conditioning — the amenities lines, room description, or any AC/climate/aircon mention. Where the confirmation doesn\'t say, check your notes/facts, and if it\'s still unknown say "unknown" rather than guessing. Do NOT claim a hotel has AC unless you actually saw evidence.',
    "",
    "Then send Ari ONE clean iMessage (owner@example.test) with a short per-hotel rundown — hotel: yes / no / unknown, one line each, plus a one-line note on how you'd confirm the unknowns (e.g. checking the hotel site or emailing them). Keep it text-length and warm. Your iMessage sending is fixed and working, so it should go through. Send it once and confirm delivery — do not retry on error, just report back what happened.",
  ].join("\n")

  it("does not hold a long standalone instruction that merely contains a correction word", () => {
    const frame = buildOrientationFrame({
      channel: "mcp",
      messages: [{ role: "user", content: julyIncidentSpeech }],
    })

    expect(frame.signals).toContain("correction_marker")
    expect(frame.actionPolicy).toEqual({ mode: "normal" })
  })

  it("still holds a long correction when a structured output is the thing to disambiguate", () => {
    const frame = buildOrientationFrame({
      channel: "mcp",
      messages: [{ role: "user", content: julyIncidentSpeech }],
      structuredOutputs: [
        {
          schemaVersion: 1,
          id: "structured-evt-hotels-1",
          kind: "ordered_list",
          sourceEventId: "evt-hotels",
          recordedAt: "2026-07-27T07:24:51.000Z",
          items: [
            { label: "1", text: "Ruby Mimi Zurich" },
            { label: "2", text: "Hotel Marthof Basel" },
          ],
        },
      ],
    })

    expect(frame.priorAssistantReferents).toEqual([])
    expect(frame.actionPolicy).toMatchObject({ mode: "correction_hold", triggeredBy: "actually" })
  })

  it("still holds a long correction when there is a concrete referent to resolve", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: "1. Zurich leg\n2. Basel leg" },
        {
          role: "user",
          content: "no, that is the wrong leg — I meant the other one, please redo the itinerary and resend it to the group once you are done",
        },
      ],
    })

    expect(frame.actionPolicy).toMatchObject({
      mode: "correction_hold",
      blockedMutationKinds: ["durable_state_write", "external_side_effect"],
    })
  })

  it("keeps holding a terse ambiguous correction with nothing to inspect", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: "Done." },
        { role: "user", content: "no, not that one" },
      ],
    })

    expect(frame.actionPolicy).toMatchObject({
      mode: "correction_hold",
      triggeredBy: "not that",
    })
  })

  it("names a leading 'no' as the trigger when no other marker matched", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: "Done." },
        { role: "user", content: "no, use the other lane" },
      ],
    })

    expect(frame.actionPolicy).toMatchObject({ mode: "correction_hold", triggeredBy: "no" })
  })

  it("emits a greppable armed event naming what is blocked and what clears it", () => {
    const events: Array<{ event: string; meta?: Record<string, unknown> }> = []
    const restore = registerGlobalLogSink((entry) => {
      events.push({ event: entry.event, meta: entry.meta })
    })

    try {
      buildOrientationFrame({
        channel: "cli",
        messages: [
          { role: "assistant", content: "1. Keep minimax\n2. Switch to codex" },
          { role: "user", content: "the first one" },
        ],
      })
    } finally {
      restore()
    }

    const armed = events.find((entry) => entry.event === "orientation.correction_hold_armed")
    expect(armed?.meta).toMatchObject({
      channel: "cli",
      speechKind: "utterance",
      signals: ["terse_referent"],
      blockedMutationKinds: ["durable_state_write", "external_side_effect"],
      referentCount: 2,
      speechWordCount: 3,
    })
    expect(String(armed?.meta?.clearedBy)).toContain("orientation_get")
  })

  it("does not emit the armed event for ordinary turns", () => {
    const events: string[] = []
    const restore = registerGlobalLogSink((entry) => {
      events.push(entry.event)
    })

    try {
      buildOrientationFrame({
        channel: "cli",
        messages: [{ role: "user", content: "please run the tests" }],
      })
    } finally {
      restore()
    }

    expect(events).toContain("orientation.frame_built")
    expect(events).not.toContain("orientation.correction_hold_armed")
  })

  // ── Reactions are approval, never corrections ───────────────────────────
  it("never arms a hold from a reaction, even when the quoted message reads like a correction", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      speechKind: "reaction",
      messages: [
        { role: "assistant", content: "1. Zurich\n2. Basel" },
        { role: "user", content: 'loved your message: "actually that was the wrong one, hang on"' },
      ],
      structuredOutputs: [
        {
          schemaVersion: 1,
          id: "structured-evt-reaction-1",
          kind: "ordered_list",
          sourceEventId: "evt-reaction",
          recordedAt: "2026-07-27T07:53:25.000Z",
          items: [
            { label: "1", text: "Zurich" },
            { label: "2", text: "Basel" },
          ],
        },
      ],
    })

    expect(frame.signals).toEqual([])
    expect(frame.actionPolicy).toEqual({ mode: "normal" })
    expect(frame.speechKind).toBe("reaction")
  })

  it("does not arm a hold for a terse reaction over prior referents", () => {
    const frame = buildOrientationFrame({
      channel: "bluebubbles",
      speechKind: "reaction",
      messages: [
        { role: "assistant", content: "1. Keep minimax\n2. Switch to codex" },
        { role: "user", content: "liked a message: \"correct\"" },
      ],
    })

    expect(frame.actionPolicy).toEqual({ mode: "normal" })
  })

  it("renders the hold remedy and the reaction speech kind", () => {
    const held = renderOrientationFrame(buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: "1. Minimax\n2. OpenAI Codex" },
        { role: "user", content: "correct" },
      ],
    }))

    expect(held).toContain("policy blocks: durable_state_write, external_side_effect")
    expect(held).toContain("policy clears when: Resolve the referent")
    expect(held).not.toContain("speech kind:")
    expect(held).toContain('policy trigger: correction marker "correct" in current user speech')

    // terse_referent alone has no marker word to name
    const terseOnly = renderOrientationFrame(buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "assistant", content: "1. Minimax\n2. OpenAI Codex" },
        { role: "user", content: "the first one" },
      ],
    }))

    expect(terseOnly).toContain("action policy: correction_hold")
    expect(terseOnly).not.toContain("policy trigger:")

    const reacted = renderOrientationFrame(buildOrientationFrame({
      channel: "bluebubbles",
      speechKind: "reaction",
      messages: [{ role: "user", content: 'loved your message: "shipped"' }],
    }))

    expect(reacted).toContain("speech kind: reaction")
  })

  it("renders frames without source metadata", () => {
    const frame = buildOrientationFrame({
      channel: "cli",
      messages: [
        { role: "user", content: "ordinary request" },
      ],
    })

    const rendered = renderOrientationFrame(frame)

    expect(rendered).toContain("channel: cli")
    expect(rendered).not.toContain("source:")
  })

  it("renders the exact prior-work authority labels without guessing from text", () => {
    expect(priorWorkInstruction(false)).toBe("Background only; do not execute.")
    expect(priorWorkInstruction(true)).toBe("Prior work explicitly resumed by the current trigger.")
    expect(labelPriorWorkSurface("", false)).toBe("")
    expect(labelPriorWorkSurface("**Next:** stale action", false)).toBe(
      "**Next:**\nBackground only; do not execute.\nstale action",
    )
    expect(labelPriorWorkSurface("## stale work\ncontinue it", true)).toBe(
      "## stale work\nPrior work explicitly resumed by the current trigger.\ncontinue it",
    )
    expect(labelPriorWorkSurface("**Owed:**", false)).toBe(
      "**Owed:**\nBackground only; do not execute.",
    )
    expect(labelPriorWorkSurface("continue an unheaded stale action", false)).toBe(
      "Background only; do not execute.\ncontinue an unheaded stale action",
    )
  })
})

describe("a reply to an earlier message (2026-10-28: \"yes please\" to the book question was taken as a yes to the newer download question)", () => {
  it("says someone else is reading once the owner hands the chat over, from the newest message only", async () => {
    const { buildOrientationFrame, renderOrientationFrame, stampHandedOver } = await import("../../heart/orientation-frame")
    const message = { role: "user" as const, content: "something silly" }
    stampHandedOver(message, { by: "Alex", words: "say hi to Sam!\nAsk what she wants." })
    const frame = buildOrientationFrame({ channel: "telegram", messages: [message] })
    expect(renderOrientationFrame(frame)).toContain(`- who is reading: Alex handed this chat to someone else, who is here now unless Alex says they are back. Alex's words: "say hi to Sam!\\nAsk what she wants."`)
    expect(frame.actionPolicy.mode).toBe("normal")
    expect(buildOrientationFrame({ channel: "telegram", messages: [message, { role: "user", content: "back now" }] }).source).toBeUndefined()
  })

  it("frames the replied-to message and reads its options, not the latest message's", async () => {
    const { buildOrientationFrame, renderOrientationFrame, stampReplyingToText } = await import("../../heart/orientation-frame")
    const reply = { role: "user" as const, content: "yes please!!!" }
    stampReplyingToText(reply, "  want it sent to your PocketBook?\n1. yes\n2. no  ")
    const frame = buildOrientationFrame({ channel: "telegram", messages: [
      { role: "assistant", content: "want it sent to your PocketBook?\n1. yes\n2. no" },
      { role: "assistant", content: "three episodes are stuck:\n1. keep waiting\n2. give up\n3. retry E03" },
      reply,
    ] })

    expect(frame.source).toEqual({ kind: "telegram", replyingToText: "want it sent to your PocketBook?\n1. yes\n2. no" })
    expect(frame.priorAssistantReferents.map((item) => item.text)).toEqual(["yes", "no"])
    expect(renderOrientationFrame(frame)).toContain("- replying to: want it sent to your PocketBook?")
  })

  it("keeps a sense's own source and ignores a blank stamp", async () => {
    const { buildOrientationFrame, stampReplyingToText } = await import("../../heart/orientation-frame")
    const reply = { role: "user" as const, content: "ok" }
    stampReplyingToText(reply, "   ")
    const frame = buildOrientationFrame({ channel: "bluebubbles", messages: [reply], source: { kind: "bluebubbles", lane: "top_level" } })

    expect(frame.source).toEqual({ kind: "bluebubbles", lane: "top_level" })
  })

  it("never overwrites the replied-to text a sense set itself", async () => {
    const { buildOrientationFrame, stampReplyingToText } = await import("../../heart/orientation-frame")
    const reply = { role: "user" as const, content: "yes" }
    stampReplyingToText(reply, "from the session")
    const frame = buildOrientationFrame({ channel: "teams", messages: [reply], source: { kind: "teams", replyingToText: "from the sense" } })

    expect(frame.source?.replyingToText).toBe("from the sense")
  })
  it.each([
    ["agent", "- replying to (your message): pick one?"],
    ["person", "- replying to (their own earlier message): pick one?"],
    ["other", "- replying to (someone else's message): pick one?"],
  ] as const)("says whose words a %s reply quotes", async (author, line) => {
    const { buildOrientationFrame, renderOrientationFrame, stampReplyingToText } = await import("../../heart/orientation-frame")
    const reply = { role: "user" as const, content: "that one" }
    stampReplyingToText(reply, "pick one?", author)
    const frame = buildOrientationFrame({ channel: "telegram", messages: [reply] })

    expect(frame.source).toEqual({ kind: "telegram", replyingToText: "pick one?", replyingToAuthor: author })
    expect(renderOrientationFrame(frame)).toContain(line)
  })

  it("reads list options only from the agent's own quoted message, not the person's", async () => {
    const { buildOrientationFrame, stampReplyingToText } = await import("../../heart/orientation-frame")
    const reply = { role: "user" as const, content: "the second" }
    stampReplyingToText(reply, "my list:\n1. milk\n2. eggs", "person")
    const frame = buildOrientationFrame({ channel: "telegram", messages: [
      { role: "assistant", content: "which show?\n1. Abbott\n2. Severance" },
      reply,
    ] })

    expect(frame.priorAssistantReferents.map((item) => item.text)).toEqual(["Abbott", "Severance"])
  })

  it("ignores an author stamp that is not one of the three kinds", async () => {
    const { buildOrientationFrame } = await import("../../heart/orientation-frame")
    const reply = { role: "user" as const, content: "ok", _replyingToText: "quoted", _replyingToAuthor: "bot" } as unknown as { role: "user"; content: string }
    const frame = buildOrientationFrame({ channel: "telegram", messages: [reply] })

    expect(frame.source).toEqual({ kind: "telegram", replyingToText: "quoted" })
  })
})

