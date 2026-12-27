import { beforeEach, describe, expect, it, vi } from "vitest"

const emitNervesEvent = vi.fn()

vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: (...args: unknown[]) => emitNervesEvent(...args),
}))

describe("tool loop guard", () => {
  beforeEach(() => {
    emitNervesEvent.mockReset()
  })

  it("allows fresh tool calls", async () => {
    const { createToolLoopState, detectToolLoop } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    expect(detectToolLoop(state, "coding_status", { sessionId: "coding-001" })).toEqual({ stuck: false })
    expect(emitNervesEvent).not.toHaveBeenCalled()
  })

  it("detects repeated poll calls with no progress", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
    }

    const result = detectToolLoop(state, "coding_status", { sessionId: "coding-001" })
    expect(result).toMatchObject({
      stuck: true,
      detector: "known_poll_no_progress",
      count: 3,
    })
    expect(result.message).toContain("stop polling")
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "engine.tool_loop_detected",
      component: "engine",
    }))
  })

  it("detects generic repeated calls with the same outcome", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 4; count++) {
      recordToolOutcome(state, "read_file", { path: "/tmp/a.txt" }, "same file", true)
    }

    const result = detectToolLoop(state, "read_file", { path: "/tmp/a.txt" })
    expect(result).toMatchObject({
      stuck: true,
      detector: "generic_repeat",
      count: 4,
    })
    expect(result.message).toContain("change approach")
  })

  it("detects ping-pong polling between status surfaces", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
      recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: no change", true)
    }

    const result = detectToolLoop(state, "coding_status", { sessionId: "coding-001" })
    expect(result).toMatchObject({
      stuck: true,
      detector: "ping_pong",
      pairedToolName: "coding_tail",
    })
    expect(result.message).toContain("status checks")
  })

  it("detects ping-pong regardless of which side of the pair is retried next", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
      recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: no change", true)
    }

    const result = detectToolLoop(state, "coding_tail", { sessionId: "coding-001" })
    expect(result).toMatchObject({
      stuck: true,
      detector: "ping_pong",
      pairedToolName: "coding_status",
    })
  })

  it("does not flag a broken ping-pong sequence", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
    recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: waiting", true)
    recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
    recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: changed", true)
    recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
    recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: waiting", true)

    expect(detectToolLoop(state, "coding_status", { sessionId: "coding-001" })).toEqual({ stuck: false })
  })

  it("does not treat non-poll tools as ping-pong state checks", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(state, "read_file", { path: "/tmp/a.txt" }, "A", true)
      recordToolOutcome(state, "grep_files", { pattern: "todo" }, "B", true)
    }

    expect(detectToolLoop(state, "read_file", { path: "/tmp/a.txt" })).toEqual({ stuck: false })
  })

  it("does not treat the same poll tool as a ping-pong pair", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    const outcomes = ["queued", "running", "waiting", "queued", "running", "waiting"]
    for (const outcome of outcomes) {
      recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, outcome, true)
    }

    expect(detectToolLoop(state, "coding_status", { sessionId: "coding-001" })).toEqual({ stuck: false })
  })

  it("does not flag a ping-pong pattern when the next call leaves the pair", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
      recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: no change", true)
    }

    expect(detectToolLoop(state, "read_file", { path: "/tmp/status.txt" })).toEqual({ stuck: false })
  })

  it("never refuses a new call for how many came before it", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 100; count++) {
      expect(detectToolLoop(state, "look_up", { step: String(count) })).toEqual({ stuck: false })
      recordToolOutcome(state, "look_up", { step: String(count) }, `result ${count}`, true)
    }
    for (const name of ["report_failure", "send_message", "settle"]) expect(detectToolLoop(state, name, { text: "found it" })).toEqual({ stuck: false })
  })

  it("knows a repeat of a call from long ago, so going round in a wide circle is not progress", async () => {
    const { TOOL_LOOP_HISTORY_LIMIT, createToolLoopState, madeProgress, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < TOOL_LOOP_HISTORY_LIMIT + 5; count++) recordToolOutcome(state, "look_up", { step: String(count) }, `result ${count}`, true)
    expect(madeProgress(state, "look_up", { step: "0" }, false)).toBe(false)
    expect(madeProgress(state, "look_up", { step: "new" }, false)).toBe(true)
  })

  it("stops counting new lookups as progress once a long run of them has only given results the turn already had", async () => {
    const { NOTHING_NEW_LIMIT, createToolLoopState, madeProgress, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    const lookUp = (step: number, result: string) => recordToolOutcome(state, "look_up", { step: String(step) }, result, true, false)
    lookUp(0, "nothing found")
    for (let step = 1; step < NOTHING_NEW_LIMIT; step++) lookUp(step, "nothing found")
    expect(madeProgress(state, "look_up", { step: "next" }, false)).toBe(true)
    lookUp(NOTHING_NEW_LIMIT, "nothing found")
    expect(madeProgress(state, "look_up", { step: "next" }, false)).toBe(false)
    // Changing something is always progress, and any new result starts the count again.
    expect(madeProgress(state, "mark_done", { step: "next" }, true)).toBe(true)
    lookUp(NOTHING_NEW_LIMIT + 1, "found it")
    expect(madeProgress(state, "look_up", { step: "next" }, false)).toBe(true)
  })

  it("counts a change that answers the same each time as progress, however many there are", async () => {
    const { createToolLoopState, madeProgress, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 200; count++) recordToolOutcome(state, "mark_done", { item: String(count) }, "ok", true, true)
    expect(madeProgress(state, "mark_done", { item: "next" }, true)).toBe(true)
  })

  it("does not flag known polls when the observed result changes", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: queued", true)
    recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: running", true)
    recordToolOutcome(state, "coding_status", { sessionId: "coding-001" }, "status: completed", true)

    expect(detectToolLoop(state, "coding_status", { sessionId: "coding-001" })).toEqual({ stuck: false })
  })

  it("tracks query_session status polling separately from search mode", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(
        state,
        "query_session",
        { mode: "status", friendId: "self", channel: "inner", key: "dialog" },
        "processing",
        true,
      )
    }

    expect(detectToolLoop(state, "query_session", { mode: "search", friendId: "self", channel: "inner", key: "dialog", query: "latest" })).toEqual({ stuck: false })
    expect(detectToolLoop(state, "query_session", { mode: "status", friendId: "self", channel: "inner", key: "dialog" })).toMatchObject({
      stuck: true,
      detector: "known_poll_no_progress",
    })
  })

  it("treats query_active_work as a live poll surface with stable args", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(state, "query_active_work", { scope: "ignored" }, "same live frame", true)
    }

    expect(detectToolLoop(state, "query_active_work", {})).toMatchObject({
      stuck: true,
      detector: "known_poll_no_progress",
      count: 3,
    })
  })

  it("normalizes missing poll identifiers to stable empty defaults", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(state, "coding_tail", {}, "tail: unchanged", true)
    }

    expect(detectToolLoop(state, "coding_tail", {})).toMatchObject({
      stuck: true,
      detector: "known_poll_no_progress",
    })

    const queryState = createToolLoopState()
    for (let count = 0; count < 3; count++) {
      recordToolOutcome(queryState, "query_session", { mode: "status" }, "idle", true)
    }

    expect(detectToolLoop(queryState, "query_session", { mode: "status" })).toMatchObject({
      stuck: true,
      detector: "known_poll_no_progress",
    })

    const blankQueryState = createToolLoopState()
    for (let count = 0; count < 4; count++) {
      recordToolOutcome(blankQueryState, "query_session", {}, "no query provided", true)
    }

    expect(detectToolLoop(blankQueryState, "query_session", {})).toMatchObject({
      stuck: true,
      detector: "generic_repeat",
    })
  })

  it("trims loop history to the configured limit", async () => {
    const { TOOL_LOOP_HISTORY_LIMIT, createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < TOOL_LOOP_HISTORY_LIMIT + 5; count++) {
      recordToolOutcome(state, "read_file", { path: `/tmp/${count}.txt` }, `file ${count}`, true)
    }

    expect(state.history).toHaveLength(TOOL_LOOP_HISTORY_LIMIT)
    expect(state.history[0]?.toolName).toBe("read_file")
  })

  it("does not flag a repeated poll when the most recent call changed args", async () => {
    const { createToolLoopState, detectToolLoop, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: same", true)
    recordToolOutcome(state, "coding_tail", { sessionId: "coding-001" }, "tail: same", true)
    recordToolOutcome(state, "coding_tail", { sessionId: "coding-002" }, "tail: same", true)

    expect(detectToolLoop(state, "coding_tail", { sessionId: "coding-001" })).toEqual({ stuck: false })
  })
})
