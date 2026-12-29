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
    const { TOOL_LOOP_HISTORY_LIMIT, createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < TOOL_LOOP_HISTORY_LIMIT + 5; count++) expect(recordToolOutcome(state, "look_up", { step: String(count) }, `result ${count}`, true)).toBe(true)
    expect(recordToolOutcome(state, "look_up", { step: "0" }, "result 0", true)).toBe(false)
    expect(recordToolOutcome(state, "look_up", { step: "new" }, "new", false)).toBe(false)
  })

  it("counts new lookups that find the same thing as progress, until a long run of them", async () => {
    const { NOTHING_NEW_LIMIT, createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    const lookUp = (n: number, answer = "nothing found") => recordToolOutcome(state, "look_up", { step: String(n) }, answer, true, false)
    for (let n = 0; n <= NOTHING_NEW_LIMIT; n++) expect(lookUp(n)).toBe(true)
    expect(lookUp(NOTHING_NEW_LIMIT + 1)).toBe(false)
    // Anything new starts the count again.
    expect(lookUp(NOTHING_NEW_LIMIT + 2, "found it")).toBe(true)
    expect(lookUp(NOTHING_NEW_LIMIT + 3)).toBe(true)
  })

  it("counts one call that answers something new each time as progress, for as long as it does", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let page = 0; page < 200; page++) expect(recordToolOutcome(state, "next_page", { list: "guests" }, `page ${page}`, true, false)).toBe(true)
    expect(recordToolOutcome(state, "next_page", { list: "guests" }, "page 199", true, false)).toBe(false)
  })

  it("counts a change that answers the same each time as progress, however many there are", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let count = 0; count < 200; count++) expect(recordToolOutcome(state, "mark_done", { item: String(count) }, "ok", true, true)).toBe(true)
  })

  it("counts a retry that works after a failed try as progress", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    for (let item = 0; item < 20; item++) {
      expect(recordToolOutcome(state, "mark_done", { item: String(item) }, "busy", false)).toBe(false)
      expect(recordToolOutcome(state, "mark_done", { item: String(item) }, "done", true)).toBe(true)
    }
  })

  it("never takes an answer that says the call failed for something new, but counts the retry that works", async () => {
    const { NOTHING_NEW_LIMIT, createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")
    const state = createToolLoopState()
    const call = (n: number, answer: string, failed: boolean) => recordToolOutcome(state, "mark_done", { item: String(n) }, answer, true, true, failed)
    for (let n = 0; n < 200; n++) {
      expect(call(n, `error: ${n} is busy`, true)).toBe(true)
      expect(call(n, "done", false)).toBe(true)
    }
    for (let n = 200; n < 200 + NOTHING_NEW_LIMIT; n++) expect(call(n, `error: no item ${n}`, true)).toBe(true)
    expect(call(999, "error: no item 999", true)).toBe(false)
  })

  it("sees one shell command behind different waits, and different photos to one friend", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    const wait = (command: string) => recordToolOutcome(state, "shell", { command }, "queued", true)
    expect([wait("sleep 5; gh run view 1"), wait("sleep 10s && gh run view 1"), wait("gh run view 1"), wait("gh run view 2")]).toEqual([true, false, false, true])
    for (let photo = 0; photo < 20; photo++) expect(recordToolOutcome(state, "surface", { friendId: "sam", imagePath: `/photos/${photo}.jpg` }, "sent", true)).toBe(true)
  })

  it("sees one request behind differently worded reasons", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")
    const state = createToolLoopState()
    const check = (reason: string, answer: string) => recordToolOutcome(state, "mail_recent", { limit: "5", reason }, answer, true, false)
    expect([check("looking for the code", "no new mail"), check("checking again", "no new mail"), check("once more", "the code is here")]).toEqual([true, false, true])
  })

  it("does not take a new time on the same mail index for news", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")
    const state = createToolLoopState()
    const refresh = (messages: number, minute: number) => recordToolOutcome(state, "mail_index_refresh", {}, `mail search index refreshed.\nvisible messages: ${messages}\nindexed at: 2027-01-01T00:0${minute}:00.000Z`, true, false)
    expect([refresh(4, 1), refresh(4, 2), refresh(5, 3)]).toEqual([true, false, true])
  })

  it("sees the same command in another folder as another command", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")
    const state = createToolLoopState()
    const edit = (cwd?: string) => recordToolOutcome(state, "shell", { command: "git tag -f done", ...(cwd ? { cwd } : {}) }, "", true)
    expect([edit(), edit("/a"), edit("/b"), edit("/a")]).toEqual([true, true, true, false])
  })

  it("counts another agent's new words as progress, not new ids, times, wordings or a longer history of the same words", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")
    const state = createToolLoopState()
    let asked = 0
    const history: unknown[] = []
    const ask = (friend: string, reply: string, status: Record<string, unknown> = {}, more: Record<string, unknown> = {}) => {
      history.push({ role: "ROLE_USER", messageId: `ask-${++asked}`, parts: [{ text: `any news? ${asked}` }] }, { role: "agent", messageId: `reply-${asked}`, parts: [{ text: reply }] })
      const task = JSON.stringify({ id: `task-${asked}`, status: { state: "TASK_STATE_COMPLETED", timestamp: `2027-01-01T00:00:0${asked}Z`, ...status }, history, ...more })
      return recordToolOutcome(state, "a2a_send_message", { friend_id: friend, message: `any news? ${asked}` }, "[cut to fit]", true, true, false, task)
    }
    expect([ask("robin", "not yet"), ask("robin", "not yet"), ask("robin", "it's done"), ask("robin", "it's done")]).toEqual([true, false, true, false])
    expect(ask("robin", "it's done", { message: { role: "ROLE_AGENT", parts: [{ text: "one question" }] } })).toBe(true)
    expect(ask("robin", "it's done", {}, { artifacts: [{ artifactId: "a", parts: [{ text: "the plan" }] }] })).toBe(true)
    expect(ask("sky", "it's done")).toBe(true)
    const sealed = (n: number) => recordToolOutcome(state, "a2a_send_message", { friend_id: "wren", message: `hello ${n}` }, "sealed message delivered to Wren", true)
    expect([sealed(1), sealed(2)]).toEqual([true, false])
  })

  it("tells what a shell check found from its own headings, the time and how long ago it was", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")
    const state = createToolLoopState()
    const look = (command: string, answer: string) => recordToolOutcome(state, "shell", { command }, answer, true, false)
    expect(look("gh run view 1 # first", "started about 3 minutes ago\nqueued")).toBe(true)
    expect(look("gh run view 1 # second", "started about 4 minutes ago\nqueued")).toBe(false)
    expect(look("gh run view 1 # third", "started about 5 minutes ago\ncompleted")).toBe(true)
    // An echoed word takes away its own line only, so the same word from the check still counts.
    expect(look("gh run view 2; echo completed", "queued\ncompleted")).toBe(true)
    expect(look("gh run view 2; echo completed", "completed\ncompleted")).toBe(true)
    expect(look("date; gh run view 3", "Fri Jan  1 10:00:01 UTC 2027\nrunning")).toBe(true)
    expect(look("date; gh run view 3", "Fri Jan  1 10:00:31 UTC 2027\nrunning")).toBe(false)
    // Without `date`, a time is part of the answer.
    expect(look("cat next-train", "10:00")).toBe(true)
    expect(look("cat next-train", "10:30")).toBe(true)
  })

  it("counts a message as progress once for each person it goes to, whatever it says", async () => {
    const { createToolLoopState, recordToolOutcome } = await import("../../heart/tool-loop")

    const state = createToolLoopState()
    const send = (friendId: string, content: string) => recordToolOutcome(state, "send_message", { friendId, channel: "teams", content }, `sent ${content}`, true)
    expect([send("sam", "hi"), send("alex", "hi"), send("sam", "still waiting"), send("alex", "still waiting 2")]).toEqual([true, true, false, false])
    for (const [name, to, words] of [["surface", "friendId", "content"], ["teams_send_message", "user_id", "message"]] as const) {
      const tell = (who: string, what: string) => recordToolOutcome(state, name, { [to]: who, [words]: what }, `told ${who} ${what}`, true)
      for (let guest = 0; guest < 20; guest++) expect(tell(`guest-${guest}`, "dinner at 7")).toBe(true)
      expect(tell("guest-3", "still at 7")).toBe(false)
    }
    expect(["first", "second"].map((summary) => recordToolOutcome(state, "report_failure", { summary }, `filed ${summary}`, true))).toEqual([true, false])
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
