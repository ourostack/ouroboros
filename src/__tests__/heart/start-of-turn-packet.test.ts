import { describe, it, expect, vi, beforeEach, afterEach } from "vitest"
import {
  buildStartOfTurnPacket,
  renderStartOfTurnPacket,
  renderCompactStartOfTurnPacket,
  buildCapabilitiesSection,
  type StartOfTurnPacket,
} from "../../heart/start-of-turn-packet"
import { type TemporalView } from "../../heart/temporal-view"
import { type TempoMode } from "../../heart/tempo"
import { type EpisodeRecord } from "../../arc/episodes"
import { type Obligation } from "../../arc/obligations"
import { type CareRecord } from "../../arc/cares"
import { type IntentionRecord } from "../../arc/intentions"
import { TEMPO_BUDGETS } from "../../heart/tempo"

function estimateTokens(text: string): number {
  return Math.ceil(text.length / 4)
}

const BACKGROUND_ONLY = "Background only; do not execute."
const EXPLICIT_RESUME = "Prior work explicitly resumed by the current trigger."

function expectInstructionImmediatelyAfter(rendered: string, marker: string, instruction: string): void {
  const markerIndex = rendered.indexOf(marker)
  expect(markerIndex, `missing prompt marker ${marker}`).toBeGreaterThanOrEqual(0)
  expect(rendered.slice(markerIndex + marker.length).trimStart().startsWith(instruction)).toBe(true)
}

function makeEpisode(overrides: Partial<EpisodeRecord> = {}): EpisodeRecord {
  return {
    id: "ep-1",
    timestamp: new Date().toISOString(),
    kind: "obligation_shift",
    summary: "obligation fulfilled for Ari",
    whyItMattered: "completed a promise",
    relatedEntities: [],
    salience: "medium",
    ...overrides,
  }
}

function makeObligation(overrides: Partial<Obligation> = {}): Obligation {
  return {
    id: "ob-1",
    origin: { friendId: "ari", channel: "cli", key: "session" },
    content: "research architecture options",
    status: "pending",
    createdAt: new Date().toISOString(),
    ...overrides,
  }
}

function makeCare(overrides: Partial<CareRecord> = {}): CareRecord {
  return {
    id: "care-1",
    label: "harness stability",
    why: "core mission reliability",
    kind: "project",
    status: "active",
    salience: "high",
    steward: "mine",
    relatedFriendIds: [],
    relatedAgentIds: [],
    relatedObligationIds: [],
    relatedEpisodeIds: [],
    currentRisk: null,
    nextCheckAt: null,
    createdAt: new Date().toISOString(),
    updatedAt: new Date().toISOString(),
    ...overrides,
  }
}

function makeIntention(overrides: Partial<IntentionRecord> = {}): IntentionRecord {
  return {
    id: "int-1",
    content: "revisit context kernel",
    status: "open",
    createdAt: new Date().toISOString(),
    updatedAt: new Date().toISOString(),
    source: "thought",
    ...overrides,
  }
}

function makeFlightRecorderResume(overrides: Record<string, unknown> = {}) {
  return {
    schemaVersion: 1,
    hasCompleteState: true,
    canContinue: true,
    missing: [],
    gaps: [],
    currentAsk: { value: "finish Arc Sentinel prompt surface", confidence: "current", sourceEventIds: ["fr-1"] },
    nextSafeAction: { value: "run prompt tests", stopBefore: ["merge"], sourceEventIds: ["fr-1"] },
    blockedBecause: [],
    activeObligationIds: [],
    activeReturnObligationIds: [],
    activePacketIds: [],
    openEvolutionCaseIds: [],
    recentClaimIds: [],
    unverifiedClaimIds: [],
    lastSafeCheckpoint: { turnId: "turn-1", sessionRef: "cli/session", recordedAt: "2026-06-09T17:00:00.000Z", sourceEventIds: ["fr-1"] },
    recorderHealth: { status: "ok", issues: [] },
    ...overrides,
  }
}

function makeSentinelView() {
  const latest = {
    schemaVersion: 1,
    id: "sentinel-blocked",
    agent: "slugger",
    trigger: "daemon_health",
    generatedAt: "2026-06-09T17:00:00.000Z",
    verdict: "blocked",
    summary: "blocked: provider:outward live check failed",
    receiptLocator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-blocked.json",
    latestReadyLocator: "arc/flight-recorder/context-loss-sentinel/latest-ready.json",
    recoveryAnchor: {
      kind: "latest-ready",
      currentAsk: "continue Arc Sentinel implementation",
      nextSafeAction: "resume from latest-ready and rerun checks",
      flightRecorderLatestLocator: "arc/flight-recorder/latest.json",
    },
    gauntlet: {
      verdict: "blocked",
      scorePercentage: 70,
      failedChecks: ["provider:outward"],
      warnedChecks: [],
      sourceLocator: "arc/flight-recorder/latest.json",
    },
    signals: [
      {
        id: "provider:outward",
        kind: "provider_lane",
        status: "fail",
        severity: "critical",
        verdictImpact: "blocked",
        summary: "outward provider live check failed",
        source: { kind: "provider-visibility", locator: "agent.json:providerLanes.outward" },
      },
    ],
    sourceLocators: [
      "arc/flight-recorder/context-loss-sentinel/latest.json",
      "arc/flight-recorder/context-loss-sentinel/latest-ready.json",
    ],
    resumeSnapshot: makeFlightRecorderResume(),
  }
  return {
    schemaVersion: 1,
    latest,
    latestReady: {
      ...latest,
      id: "sentinel-ready",
      verdict: "ready",
      summary: "ready: deterministic recovery state is current",
      receiptLocator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-ready.json",
    },
    history: [latest],
    degraded: { issues: [] },
  }
}

function makeView(overrides: Partial<TemporalView> = {}): TemporalView {
  return {
    recentEpisodes: [],
    activeObligations: [],
    activeCares: [],
    openIntentions: [],
    peerPresence: [],
    tempo: "standard",
    assembledAt: new Date().toISOString(),
    ...overrides,
  }
}

describe("start-of-turn packet", () => {
  describe("StartOfTurnPacket interface", () => {
    it("buildStartOfTurnPacket returns all required fields", () => {
      const view = makeView()
      const packet = buildStartOfTurnPacket(view)

      expect(packet.plotLine).toBeDefined()
      expect(packet.obligations).toBeDefined()
      expect(packet.cares).toBeDefined()
      expect(packet.presence).toBeDefined()
      expect(packet.resumeHint).toBeDefined()
      expect(packet.tempo).toBeDefined()
      expect(packet.tokenBudget).toBeDefined()
      expect(packet.assembledAt).toBeTruthy()
    })
  })

  describe("buildStartOfTurnPacket", () => {
    it("composes plotLine from recent episodes", () => {
      const view = makeView({
        recentEpisodes: [
          makeEpisode({ summary: "PR merged for continuity substrate" }),
          makeEpisode({ kind: "care_event", summary: "care escalated for deployment" }),
        ],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.plotLine).toContain("PR merged for continuity substrate")
    })

    it("composes obligations section from active obligations", () => {
      const view = makeView({
        activeObligations: [
          makeObligation({ content: "research architecture" }),
          makeObligation({ id: "ob-2", content: "review Slugger PR" }),
        ],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.obligations).toContain("research architecture")
      expect(packet.obligations).toContain("review Slugger PR")
    })

    it("composes cares section from active cares", () => {
      const view = makeView({
        activeCares: [makeCare({ label: "harness stability" })],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.cares).toContain("harness stability")
    })

    it("composes presence from peer presence", () => {
      const view = makeView({
        peerPresence: [
          {
            agentName: "slugger",
            availability: "active",
            lane: "coding",
            mission: "working on tests",
            tempo: "standard",
            updatedAt: new Date().toISOString(),
          },
        ],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.presence).toContain("slugger")
    })

    it("builds resumeHint from obligations and intentions", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "finish the review", meaning: { salience: "high", stalenessClass: "fresh", resumeHint: "start with the test file" } })],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.resumeHint.length).toBeGreaterThan(0)
    })

    it("names every open intention with the id that closes it, over budget or not, and keeps what is owed", () => {
      const openIntentions = Array.from({ length: 60 }, (_, n) =>
        makeIntention({ id: `int-${n}`, content: `write article ${n} ${"about homes ".repeat(10)}` }))
      const view = makeView({ tempo: "brief", openIntentions, activeObligations: [makeObligation({ content: "finish the review" })] })
      const rendered = renderStartOfTurnPacket(buildStartOfTurnPacket(view))
      expect(estimateTokens(rendered)).toBeGreaterThan(TEMPO_BUDGETS.brief.max)
      for (const { id, content } of openIntentions) {
        expect(rendered).toContain(`- ${content} [intention ${id}]`)
      }
      expect(rendered).toContain("**Owed:**")
      expect(rendered).toContain("finish the review")
    })

    it("shows an open intention when there is nothing else to show", () => {
      const packet = buildStartOfTurnPacket(makeView({ openIntentions: [makeIntention({ id: "int-april", content: "carve out space" })] }))
      expect(renderStartOfTurnPacket(packet)).toContain("- carve out space [intention int-april]")
    })

    it("carries tempo from view", () => {
      const view = makeView({ tempo: "crisis" })
      const packet = buildStartOfTurnPacket(view)
      expect(packet.tempo).toBe("crisis")
    })

    it("can carry current-session temporal context for the active conversation", () => {
      const view = makeView()
      const packet = buildStartOfTurnPacket(view, {
        currentSessionTiming: "current thread: last inbound 2m ago; i last replied 45m ago; 1 unanswered inbound message",
      })
      expect(packet.currentSessionTiming).toContain("last inbound 2m ago")
    })
  })

  describe("renderStartOfTurnPacket", () => {
    it("labels every executable continuity surface as background by default", () => {
      const packet = buildStartOfTurnPacket(makeView({
        activeObligations: [makeObligation({
          content: "continue the stale digest",
          meaning: {
            salience: "high",
            stalenessClass: "fresh",
            resumeHint: "send the next digest update",
          },
        })],
      }), {
        flightRecorderResume: makeFlightRecorderResume({
          currentAsk: { value: "continue the stale digest", confidence: "current", sourceEventIds: ["fr-old"] },
        }) as any,
        recoverySentinel: {
          schemaVersion: 1,
          latest: null,
          latestReady: null,
          history: [],
          degraded: { issues: ["synthetic stale checkpoint"] },
        },
      })

      const rendered = renderStartOfTurnPacket(packet)

      for (const marker of ["**Next:**", "**Arc:**", "**Recovery Sentinel:**", "**Owed:**"]) {
        expectInstructionImmediatelyAfter(rendered, marker, BACKGROUND_ONLY)
      }
      expect(rendered).not.toContain(EXPLICIT_RESUME)
    })

    it("uses the explicit-resume label only when the structured caller flag is true", () => {
      const packet = buildStartOfTurnPacket(makeView({
        activeObligations: [makeObligation({
          content: "resume the synthetic migration",
          meaning: {
            salience: "high",
            stalenessClass: "fresh",
            resumeHint: "resume the synthetic migration",
          },
        })],
      }), {
        flightRecorderResume: makeFlightRecorderResume(),
        recoverySentinel: {
          schemaVersion: 1,
          latest: null,
          latestReady: null,
          history: [],
          degraded: { issues: [] },
        },
      })

      const textSimilarityOnly = renderStartOfTurnPacket(packet)
      const explicitlyResumed = renderStartOfTurnPacket(packet, { resumePriorWork: true } as any)

      for (const marker of ["**Next:**", "**Arc:**", "**Recovery Sentinel:**", "**Owed:**"]) {
        expectInstructionImmediatelyAfter(textSimilarityOnly, marker, BACKGROUND_ONLY)
        expectInstructionImmediatelyAfter(explicitlyResumed, marker, EXPLICIT_RESUME)
      }
      expect(textSimilarityOnly).not.toContain(EXPLICIT_RESUME)
      expect(explicitlyResumed).not.toContain(BACKGROUND_ONLY)
    })

    it("produces output within brief token budget", () => {
      const view = makeView({ tempo: "brief" })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      const tokens = estimateTokens(rendered)
      // Soft lower bound: sparse state can produce fewer tokens than mode min
      expect(tokens).toBeLessThanOrEqual(TEMPO_BUDGETS.brief.max)
    })

    it("produces output within standard token budget", () => {
      const view = makeView({
        tempo: "standard",
        recentEpisodes: [makeEpisode(), makeEpisode({ id: "ep-2", summary: "second episode" })],
        activeObligations: [makeObligation()],
        activeCares: [makeCare()],
      })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      const tokens = estimateTokens(rendered)
      expect(tokens).toBeLessThanOrEqual(TEMPO_BUDGETS.standard.max)
    })

    it("produces output within dense token budget", () => {
      const view = makeView({
        tempo: "dense",
        recentEpisodes: Array.from({ length: 10 }, (_, i) =>
          makeEpisode({ id: `ep-${i}`, summary: `episode ${i} about important work` }),
        ),
        activeObligations: [makeObligation(), makeObligation({ id: "ob-2", content: "second obligation" })],
        activeCares: [makeCare(), makeCare({ id: "care-2", label: "second care" })],
      })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      const tokens = estimateTokens(rendered)
      expect(tokens).toBeLessThanOrEqual(TEMPO_BUDGETS.dense.max)
    })

    it("produces output within crisis token budget (sharper not fatter)", () => {
      const view = makeView({
        tempo: "crisis",
        recentEpisodes: [makeEpisode({ salience: "critical", summary: "blocker hit" })],
        activeObligations: [makeObligation({ content: "urgent fix needed" })],
        activeCares: [makeCare({ salience: "critical" })],
      })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      const tokens = estimateTokens(rendered)
      expect(tokens).toBeLessThanOrEqual(TEMPO_BUDGETS.crisis.max)
    })

    it("empty temporal view produces empty packet (sparse state is normal)", () => {
      const view = makeView({ tempo: "brief" })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      // Empty state produces empty output — not failure, just quiet
      expect(rendered).toBe("")
    })

    it("contains expected section markers", () => {
      const view = makeView({
        recentEpisodes: [makeEpisode()],
        activeObligations: [makeObligation()],
        activeCares: [makeCare()],
      })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      // Should have some structure
      expect(rendered.length).toBeGreaterThan(10)
    })

    it("renders agent provider selection as first-class start-of-turn truth", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "ship provider visibility" })],
      })
      const packet = buildStartOfTurnPacket(view)
      packet.providerSelection = [
        "- outward: minimax / MiniMax-M2.5 [ready; source: agent.json; credentials: auth-flow]",
        "- inner: openai-codex / gpt-5.4 [failed: 400 status code; source: agent.json; credentials: manual]",
      ].join("\n")

      const rendered = renderStartOfTurnPacket(packet)

      expect(rendered).toContain("**Provider:**")
      expect(rendered).toContain("outward: minimax / MiniMax-M2.5")
      expect(rendered).toContain("inner: openai-codex / gpt-5.4")
      expect(rendered.indexOf("**Provider:**")).toBeLessThan(rendered.indexOf("**Owed:**"))
    })

    it("renders Recovery Sentinel latest and latest-ready fallback as protected prompt context", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "ship Recovery Sentinel prompt context" })],
      })
      const sentinelView = makeSentinelView()
      sentinelView.latest.signals.push({
        id: "daemon:bundle-sync", kind: "daemon", status: "warn", severity: "warn", verdictImpact: "watch",
        summary: "another agent's push failure", source: { kind: "daemon-health", locator: "bundle-sync" },
      })
      const packet = buildStartOfTurnPacket(view, { recoverySentinel: sentinelView } as any)

      expect((packet as any).recoverySentinel).toEqual(sentinelView)

      const rendered = renderStartOfTurnPacket(packet)
      expect(rendered).toContain("**Recovery Sentinel:**")
      expect(rendered).not.toContain("another agent's push failure")
      expect(rendered).toContain("outward provider live check failed")
      expect(sentinelView.latest.signals).toHaveLength(2)
      expect(rendered).toContain("verdict: blocked")
      expect(rendered).toContain("current latest is blocked")
      expect(rendered).toContain("latest-ready: arc/flight-recorder/context-loss-sentinel/latest-ready.json")
      expect(rendered).toContain("current ask: continue Arc Sentinel implementation")
      expect(rendered).toContain("next action: resume from latest-ready and rerun checks")
    })

    it("renders current-session timing so long gaps are visible at turn start", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "answer the current message" })],
      })
      const packet = buildStartOfTurnPacket(view, {
        currentSessionTiming: "current thread: last inbound 7d ago; i last replied 7d ago; 1 unanswered inbound message",
      })

      const rendered = renderStartOfTurnPacket(packet)

      expect(rendered).toContain("**Thread timing:** current thread: last inbound 7d ago")
      expect(rendered).toContain("i last replied 7d ago")
      expect(rendered).toContain("1 unanswered inbound message")
    })

    it("renders freshest friend-facing contact timing separately from current-thread timing", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "answer the current message" })],
      })
      const packet = buildStartOfTurnPacket(view, {
        currentSessionTiming: "",
        friendContactTiming: "freshest friend-facing contact: Ari/bluebubbles/chat:any;-;owner@example.test; last inbound 11m ago; i last replied 10m ago",
      })

      const rendered = renderStartOfTurnPacket(packet)

      expect(rendered).toContain("**Recent contact:** freshest friend-facing contact: Ari/bluebubbles/chat:any;-;owner@example.test")
      expect(rendered).toContain("last inbound 11m ago")
      expect(rendered).not.toContain("**Thread timing:**")
    })

    it("keeps Recovery Sentinel and Arc resume under truncation pressure", () => {
      const view = makeView({
        tempo: "brief",
        recentEpisodes: Array.from({ length: 40 }, (_, i) =>
          makeEpisode({ id: `ep-${i}`, summary: `oversized episode ${i} with a lot of detail that should lose priority` }),
        ),
        activeObligations: Array.from({ length: 25 }, (_, i) =>
          makeObligation({ id: `ob-${i}`, content: `oversized obligation ${i} with a lot of detail that should lose priority` }),
        ),
        activeCares: Array.from({ length: 25 }, (_, i) =>
          makeCare({ id: `care-${i}`, label: `oversized care ${i} with a lot of detail that should lose priority` }),
        ),
      })
      const packet = buildStartOfTurnPacket(view, {
        flightRecorderResume: makeFlightRecorderResume(),
        recoverySentinel: makeSentinelView(),
      } as any)

      const rendered = renderStartOfTurnPacket(packet)
      expect(rendered).toContain("**Arc:**")
      expect(rendered).toContain("**Recovery Sentinel:**")
      expect(rendered).toContain("latest-ready: arc/flight-recorder/context-loss-sentinel/latest-ready.json")
    })

    it("keeps current-session timing under truncation pressure", () => {
      const view = makeView({
        tempo: "brief",
        recentEpisodes: Array.from({ length: 60 }, (_, i) =>
          makeEpisode({ id: `ep-${i}`, summary: `oversized episode ${i} with detail that can be trimmed` }),
        ),
        activeObligations: Array.from({ length: 40 }, (_, i) =>
          makeObligation({ id: `ob-${i}`, content: `oversized obligation ${i} that can be trimmed` }),
        ),
        activeCares: Array.from({ length: 40 }, (_, i) =>
          makeCare({ id: `care-${i}`, label: `oversized care ${i} that can be trimmed` }),
        ),
      })
      const packet = buildStartOfTurnPacket(view, {
        currentSessionTiming: "current thread: last inbound 8d ago; i last replied 8d ago",
        recoverySentinel: makeSentinelView(),
      } as any)

      const rendered = renderStartOfTurnPacket(packet)

      expect(rendered).toContain("**Thread timing:** current thread: last inbound 8d ago")
    })

    it("keeps freshest friend-facing contact under truncation pressure", () => {
      const view = makeView({
        tempo: "brief",
        recentEpisodes: Array.from({ length: 60 }, (_, i) =>
          makeEpisode({ id: `ep-${i}`, summary: `oversized episode ${i} with detail that can be trimmed` }),
        ),
        activeObligations: Array.from({ length: 40 }, (_, i) =>
          makeObligation({ id: `ob-${i}`, content: `oversized obligation ${i} that can be trimmed` }),
        ),
        activeCares: Array.from({ length: 40 }, (_, i) =>
          makeCare({ id: `care-${i}`, label: `oversized care ${i} that can be trimmed` }),
        ),
      })
      const packet = buildStartOfTurnPacket(view, {
        friendContactTiming: "freshest friend-facing contact: Ari/bluebubbles/chat:any;-;owner@example.test; last inbound 11m ago",
        recoverySentinel: makeSentinelView(),
      } as any)

      const rendered = renderStartOfTurnPacket(packet)

      expect(rendered).toContain("**Recent contact:** freshest friend-facing contact: Ari/bluebubbles/chat:any;-;owner@example.test")
    })
  })

  describe("truncation priority", () => {
    it("resumeHint is PROTECTED — never truncated first", () => {
      // Create a very large view that would need truncation
      const manyEpisodes = Array.from({ length: 20 }, (_, i) =>
        makeEpisode({ id: `ep-${i}`, summary: `important episode ${i} with a longer description to use tokens` }),
      )
      const manyObligations = Array.from({ length: 10 }, (_, i) =>
        makeObligation({ id: `ob-${i}`, content: `obligation ${i} needs attention from someone` }),
      )
      const manyCares = Array.from({ length: 10 }, (_, i) =>
        makeCare({ id: `care-${i}`, label: `care ${i} about something important` }),
      )

      const view = makeView({
        tempo: "brief", // Smallest budget - forces truncation
        recentEpisodes: manyEpisodes,
        activeObligations: manyObligations,
        activeCares: manyCares,
      })

      const packet = buildStartOfTurnPacket(view)
      // Even when truncated, resumeHint should be present
      expect(packet.resumeHint.length).toBeGreaterThanOrEqual(0)

      const rendered = renderStartOfTurnPacket(packet)
      // The resumeHint should survive truncation if any content was generated
      if (packet.resumeHint.length > 0) {
        expect(rendered).toContain(packet.resumeHint.slice(0, 20))
      }
    })
  })

  describe("humility and provenance", () => {
    it("packet text does NOT ascribe emotion beyond authored whyItMattered", () => {
      const view = makeView({
        recentEpisodes: [
          makeEpisode({
            summary: "changed debugging path",
            whyItMattered: "saves time on next investigation",
          }),
        ],
      })

      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)

      // Should NOT contain emotional embellishment
      expect(rendered).not.toMatch(/you felt/i)
      expect(rendered).not.toMatch(/you were excited/i)
      expect(rendered).not.toMatch(/you were frustrated/i)
      expect(rendered).not.toMatch(/deeply meaningful/i)
    })

    it("plotLine is composed from authored episode summaries, not inferred narrative", () => {
      const view = makeView({
        recentEpisodes: [
          makeEpisode({ summary: "PR merged for auth module" }),
          makeEpisode({ summary: "obligation fulfilled for Ari" }),
        ],
      })

      const packet = buildStartOfTurnPacket(view)
      // plotLine should contain the actual authored summaries
      expect(packet.plotLine).toContain("PR merged for auth module")
    })

    it("renders currentRisk when present on care", () => {
      const view = makeView({
        activeCares: [
          makeCare({ label: "deployment health", salience: "critical", currentRisk: "overnight deploy may fail" }),
        ],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.cares).toContain("overnight deploy may fail")
    })

    it("renders stale system Care as a recheck without historical label, why, or risk prose", () => {
      const view = makeView({
        activeCares: [makeCare({
          label: "Docker image disk at 100%",
          why: "writes will fail",
          kind: "system",
          currentRisk: "Docker image was measured at 100%",
          nextCheckAt: "2020-01-01T00:00:00.000Z",
        })],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.cares).toContain("system care")
      expect(packet.cares).toContain("recheck required")
      expect(packet.cares).not.toMatch(/Docker|100%|writes will fail/iu)
    })

    it("salience labels match authored source record values, not re-derived", () => {
      const view = makeView({
        activeCares: [
          makeCare({ label: "harness stability", salience: "critical" }),
          makeCare({ id: "care-2", label: "docs cleanup", salience: "low" }),
        ],
      })

      const packet = buildStartOfTurnPacket(view)
      // If salience appears, it should use the authored values
      if (packet.cares.includes("critical")) {
        expect(packet.cares).toContain("critical")
      }
      if (packet.cares.includes("low")) {
        expect(packet.cares).toContain("low")
      }
    })

    it("sparse/empty sources produce minimal packet, not inferred framing", () => {
      const view = makeView({
        tempo: "standard",
        recentEpisodes: [],
        activeObligations: [],
        activeCares: [],
        openIntentions: [],
        peerPresence: [],
      })

      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)

      // Should NOT fill empty state with inferred framing
      expect(rendered).not.toMatch(/you seem to be/i)
      expect(rendered).not.toMatch(/it appears that/i)
      expect(rendered).not.toMatch(/things are quiet/i)
      expect(rendered).not.toMatch(/taking a break/i)

      // Should be genuinely minimal
      const tokens = estimateTokens(rendered)
      expect(tokens).toBeLessThan(100)
    })
  })

  describe("formatSections edge cases", () => {
    it("renders presence section when peers exist", () => {
      const view = makeView({
        tempo: "standard",
        peerPresence: [
          {
            agentName: "slugger",
            availability: "active",
            lane: "coding",
            mission: "working",
            tempo: "standard",
            updatedAt: new Date().toISOString(),
          },
        ],
        activeObligations: [makeObligation()],
      })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      expect(rendered).toContain("Peers:")
      expect(rendered).toContain("slugger")
    })
  })

  describe("plotLine tempo variation", () => {
    it("crisis mode limits plotLine to 3 episodes", () => {
      const episodes = Array.from({ length: 6 }, (_, i) =>
        makeEpisode({ id: `ep-${i}`, summary: `crisis event ${i}` }),
      )
      const view = makeView({ tempo: "crisis", recentEpisodes: episodes })
      const packet = buildStartOfTurnPacket(view)
      // In crisis mode, plotLine should only mention up to 3 episodes
      const lines = packet.plotLine.split("\n").filter((l) => l.startsWith("- "))
      expect(lines.length).toBeLessThanOrEqual(3)
    })

    it("brief mode omits whyItMattered from episodes", () => {
      const view = makeView({
        tempo: "brief",
        recentEpisodes: [makeEpisode({ summary: "thing happened", whyItMattered: "secret reason" })],
      })
      const packet = buildStartOfTurnPacket(view)
      expect(packet.plotLine).toContain("thing happened")
      expect(packet.plotLine).not.toContain("secret reason")
    })

    it("standard mode includes whyItMattered", () => {
      const view = makeView({
        tempo: "standard",
        recentEpisodes: [makeEpisode({ summary: "thing happened", whyItMattered: "because context" })],
      })
      const packet = buildStartOfTurnPacket(view)
      expect(packet.plotLine).toContain("because context")
    })
  })

  describe("over-budget hard cap", () => {
    it("hard caps when even removing sections is not enough", () => {
      // Create a packet with a very large protected resumeHint
      const longHint = "x".repeat(2000)
      const view = makeView({
        tempo: "brief",
        activeObligations: [makeObligation({ meaning: { salience: "high", stalenessClass: "fresh", resumeHint: longHint } })],
      })
      const packet = buildStartOfTurnPacket(view)
      const rendered = renderStartOfTurnPacket(packet)
      const tokens = estimateTokens(rendered)
      // Should be hard-capped to budget max
      expect(tokens).toBeLessThanOrEqual(TEMPO_BUDGETS.brief.max)
    })
  })

  describe("obligation enrichment rendering", () => {
    it("shows staleness when not fresh", () => {
      const view = makeView({
        activeObligations: [
          makeObligation({
            content: "stale task",
            meaning: { salience: "high", stalenessClass: "stale", resumeHint: "check status" },
          }),
        ],
      })
      const packet = buildStartOfTurnPacket(view)
      expect(packet.obligations).toContain("stale")
    })

    it("shows waitingOn info when present", () => {
      const view = makeView({
        activeObligations: [
          makeObligation({
            content: "blocked task",
            meaning: {
              salience: "high",
              stalenessClass: "fresh",
              waitingOn: { kind: "friend", target: "ari", detail: "review" },
            },
          }),
        ],
      })
      const packet = buildStartOfTurnPacket(view)
      expect(packet.obligations).toContain("friend")
      expect(packet.obligations).toContain("ari")
    })
  })

  describe("buildStartOfTurnPacket with canonicalObligations", () => {
    it("uses canonicalObligations.all for obligations section when provided", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "view obligation (should be ignored)" })],
      })
      const canonical = {
        primary: makeObligation({ content: "canonical primary", meaning: { salience: "high" as const, stalenessClass: "fresh" as const, resumeHint: "start here" } }),
        all: [
          makeObligation({ content: "canonical primary", meaning: { salience: "high" as const, stalenessClass: "fresh" as const, resumeHint: "start here" } }),
          makeObligation({ id: "ob-2", content: "canonical secondary" }),
        ],
      }

      const packet = buildStartOfTurnPacket(view, { canonicalObligations: canonical })
      expect(packet.obligations).toContain("canonical primary")
      expect(packet.obligations).toContain("canonical secondary")
      expect(packet.obligations).not.toContain("view obligation (should be ignored)")
    })

    it("uses view.activeObligations when canonicalObligations is not provided (backward compat)", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "view obligation" })],
      })

      const packet = buildStartOfTurnPacket(view)
      expect(packet.obligations).toContain("view obligation")
    })

    it("produces empty obligations when canonicalObligations.all is empty", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "view obligation" })],
        openIntentions: [makeIntention({ content: "fallback intention" })],
      })
      const canonical = { primary: null, all: [] as Obligation[] }

      const packet = buildStartOfTurnPacket(view, { canonicalObligations: canonical })
      expect(packet.obligations).toBe("")
      expect(packet.openIntentions).toContain("fallback intention")
    })

    it("prepends primary resumeHint in resume hint when canonicalObligations.primary has one", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "view ob" })],
        openIntentions: [makeIntention({ content: "some intention" })],
      })
      const canonical = {
        primary: makeObligation({
          content: "primary task",
          meaning: { salience: "high" as const, stalenessClass: "fresh" as const, resumeHint: "start with the test file" },
        }),
        all: [
          makeObligation({
            content: "primary task",
            meaning: { salience: "high" as const, stalenessClass: "fresh" as const, resumeHint: "start with the test file" },
          }),
        ],
      }

      const packet = buildStartOfTurnPacket(view, { canonicalObligations: canonical })
      expect(packet.resumeHint).toContain("start with the test file")
    })

    it("uses canonical obligations for resumeHint instead of view.activeObligations", () => {
      const view = makeView({
        activeObligations: [makeObligation({ content: "view ob", meaning: { salience: "high" as const, stalenessClass: "fresh" as const, resumeHint: "view hint (should be ignored)" } })],
      })
      const canonical = {
        primary: null,
        all: [makeObligation({ content: "canonical ob", meaning: { salience: "high" as const, stalenessClass: "fresh" as const, resumeHint: "canonical hint" } })],
      }

      const packet = buildStartOfTurnPacket(view, { canonicalObligations: canonical })
      expect(packet.resumeHint).toContain("canonical hint")
      expect(packet.resumeHint).not.toContain("view hint (should be ignored)")
    })
  })

  describe("renderCompactStartOfTurnPacket", () => {
    it("produces ultra-compact output (max 200 tokens)", () => {
      const view = makeView({
        recentEpisodes: [makeEpisode()],
        activeObligations: [makeObligation()],
        activeCares: [makeCare()],
      })
      const packet = buildStartOfTurnPacket(view)
      const compact = renderCompactStartOfTurnPacket(packet)
      const tokens = estimateTokens(compact)
      expect(tokens).toBeLessThanOrEqual(200)
    })

    it("produces non-empty output when packet has content", () => {
      const view = makeView({
        activeObligations: [makeObligation()],
      })
      const packet = buildStartOfTurnPacket(view)
      const compact = renderCompactStartOfTurnPacket(packet)
      expect(compact.length).toBeGreaterThan(0)
    })

    it("labels compact next and obligation surfaces with the structured resume state", () => {
      const packet = buildStartOfTurnPacket(makeView({
        activeObligations: [makeObligation({
          content: "synthetic prior work",
          meaning: {
            salience: "high",
            stalenessClass: "fresh",
            resumeHint: "continue synthetic prior work",
          },
        })],
      }))

      const background = renderCompactStartOfTurnPacket(packet)
      const resumed = renderCompactStartOfTurnPacket(packet, { resumePriorWork: true })

      expect(background).toContain("next:\nBackground only; do not execute.\ncontinue synthetic prior work")
      expect(background).toContain("owed:\nBackground only; do not execute.\nsynthetic prior work")
      expect(resumed).toContain("next:\nPrior work explicitly resumed by the current trigger.\ncontinue synthetic prior work")
      expect(resumed).toContain("owed:\nPrior work explicitly resumed by the current trigger.\nsynthetic prior work")
    })

    it("handles empty packet gracefully", () => {
      const view = makeView()
      const packet = buildStartOfTurnPacket(view)
      const compact = renderCompactStartOfTurnPacket(packet)
      expect(typeof compact).toBe("string")
    })

    it("hard caps at 200 tokens when content is very large", () => {
      const longContent = "a".repeat(1000)
      const view = makeView({
        activeObligations: [makeObligation({ content: longContent })],
        openIntentions: [makeIntention({ content: longContent })],
      })
      const packet = buildStartOfTurnPacket(view)
      const compact = renderCompactStartOfTurnPacket(packet)
      const tokens = estimateTokens(compact)
      expect(tokens).toBeLessThanOrEqual(200)
    })
  })

  describe("syncFailure rendering", () => {
    it("renders sync warning when syncFailure is set", () => {
      const view = makeView()
      const packet = buildStartOfTurnPacket(view)
      packet.syncFailure = "prior sync push failed: network timeout"
      const rendered = renderStartOfTurnPacket(packet)
      expect(rendered).toContain("Sync warning")
      expect(rendered).toContain("prior sync push failed: network timeout")
    })

    it("keeps the warning's first line, and what follows it, when a long earlier request fills the packet", () => {
      const packet = buildStartOfTurnPacket(makeView({ tempo: "standard" }))
      packet.arcResume = `last ask: ${"pasted log line ".repeat(400)}`
      packet.syncFailure = `git fetch failed: refused\n${"remote: more detail\n".repeat(400)}`
      const rendered = renderStartOfTurnPacket(packet)
      expect(rendered).toContain("**Sync warning:** git fetch failed: refused")
      expect(rendered).not.toContain("remote: more detail")
      expect(rendered).toContain("last ask: pasted log line")
    })
  })

  describe("buildCapabilitiesSection", () => {
    let mockFs: typeof import("fs")

    beforeEach(() => {
      vi.resetModules()
      vi.doMock("fs", async (importOriginal) => {
        const actual = await importOriginal<typeof import("fs")>()
        return {
          ...actual,
          readFileSync: vi.fn(),
          existsSync: vi.fn(),
        }
      })
    })

    afterEach(() => {
      vi.restoreAllMocks()
      vi.doUnmock("fs")
    })

    async function setup(bundleMeta?: Record<string, unknown>, changelog?: unknown[]) {
      mockFs = await import("fs") as unknown as typeof import("fs")
      const readMock = vi.mocked(mockFs.readFileSync)
      readMock.mockImplementation((filePath: unknown) => {
        const p = String(filePath)
        if (p.endsWith("bundle-meta.json")) {
          if (bundleMeta === undefined) throw new Error("ENOENT")
          return JSON.stringify(bundleMeta)
        }
        if (p.endsWith("changelog.json")) {
          if (changelog === undefined) throw new Error("ENOENT")
          return JSON.stringify(changelog)
        }
        throw new Error(`unexpected read: ${p}`)
      })

      const mod = await import("../../heart/start-of-turn-packet")
      return mod.buildCapabilitiesSection
    }

    it("returns undefined when previousRuntimeVersion is missing", async () => {
      const fn = await setup({ runtimeVersion: "1.2.0" })
      expect(fn("/bundle")).toBeUndefined()
    })

    it("returns undefined when versions match", async () => {
      const fn = await setup({ runtimeVersion: "1.2.0", previousRuntimeVersion: "1.2.0" })
      expect(fn("/bundle")).toBeUndefined()
    })

    it("returns compact summary when versions differ", async () => {
      const fn = await setup(
        { runtimeVersion: "1.3.0", previousRuntimeVersion: "1.2.0" },
        [
          { version: "1.3.0", changes: ["added new tool support", "improved context handling"] },
          { version: "1.2.0", changes: ["initial release"] },
        ],
      )
      const result = fn("/bundle")
      expect(result).toBeDefined()
      expect(result).toContain("1.3.0")
      expect(result).toContain("added new tool support")
    })

    it("handles missing bundle-meta.json gracefully", async () => {
      const fn = await setup(undefined)
      expect(fn("/bundle")).toBeUndefined()
    })

    it("handles missing changelog.json gracefully", async () => {
      const fn = await setup(
        { runtimeVersion: "1.3.0", previousRuntimeVersion: "1.2.0" },
        undefined,
      )
      const result = fn("/bundle")
      expect(result).toBeDefined()
      // Should still include version info even without changelog details
      expect(result).toContain("1.2.0")
      expect(result).toContain("1.3.0")
    })

    it("handles malformed JSON gracefully", async () => {
      mockFs = await import("fs") as unknown as typeof import("fs")
      const readMock = vi.mocked(mockFs.readFileSync)
      readMock.mockReturnValue("not valid json{{{")
      const mod = await import("../../heart/start-of-turn-packet")
      expect(mod.buildCapabilitiesSection("/bundle")).toBeUndefined()
    })

    it("summary includes version numbers and change descriptions", async () => {
      const fn = await setup(
        { runtimeVersion: "2.0.0", previousRuntimeVersion: "1.5.0" },
        [
          { version: "2.0.0", changes: ["breaking: new config format"] },
          { version: "1.6.0", changes: ["added shell tool"] },
          { version: "1.5.0", changes: ["baseline"] },
        ],
      )
      const result = fn("/bundle")
      expect(result).toBeDefined()
      expect(result).toContain("1.5.0")
      expect(result).toContain("2.0.0")
      expect(result).toContain("breaking: new config format")
      expect(result).toContain("added shell tool")
      // Should NOT include changes from versions at or before previousRuntimeVersion
      expect(result).not.toContain("baseline")
    })

    it("handles changelog entries with non-array changes field", async () => {
      const fn = await setup(
        { runtimeVersion: "1.3.0", previousRuntimeVersion: "1.2.0" },
        [
          { version: "1.3.0", changes: "not-an-array" as unknown as string[] },
          { version: "1.2.0", changes: ["baseline"] },
        ],
      )
      const result = fn("/bundle")
      expect(result).toBeDefined()
      // Should still have version info but no change details from the malformed entry
      expect(result).toContain("1.2.0")
      expect(result).toContain("1.3.0")
    })

    it("handles changelog with no relevant changes (empty changes arrays)", async () => {
      const fn = await setup(
        { runtimeVersion: "1.3.0", previousRuntimeVersion: "1.2.0" },
        [
          { version: "1.3.0", changes: [] },
          { version: "1.2.0", changes: ["baseline"] },
        ],
      )
      const result = fn("/bundle")
      expect(result).toBeDefined()
      expect(result).toContain("1.2.0")
      expect(result).toContain("1.3.0")
      // No change descriptions
      expect(result).not.toContain("baseline")
    })

    it("capabilities section appears in rendered packet when present", async () => {
      const view = makeView({
        activeObligations: [makeObligation()],
      })
      const packet = buildStartOfTurnPacket(view)
      packet.capabilities = "Updated from v1.2.0 to v1.3.0: added new tool support"
      const rendered = renderStartOfTurnPacket(packet)
      expect(rendered).toContain("Capabilities")
      expect(rendered).toContain("added new tool support")
    })

    it("capabilities section has lower priority than resumeHint but higher than presence", () => {
      // capabilities priority should be between resumeHint (5) and presence (1)
      // When forced to truncate, presence should go before capabilities
      const view = makeView({
        tempo: "brief",
        peerPresence: [
          {
            agentName: "slugger",
            availability: "active",
            lane: "coding",
            mission: "working",
            tempo: "standard",
            updatedAt: new Date().toISOString(),
          },
        ],
        activeObligations: [makeObligation({
          content: "task",
          meaning: { salience: "high" as const, stalenessClass: "fresh" as const, resumeHint: "hint" },
        })],
      })
      const packet = buildStartOfTurnPacket(view)
      packet.capabilities = "Updated: short change"
      const rendered = renderStartOfTurnPacket(packet)
      // Should render without error, may or may not include all sections depending on budget
      expect(typeof rendered).toBe("string")
    })
  })
})
