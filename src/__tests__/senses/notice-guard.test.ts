import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import {
  applyPauseCommand, evaluateOutboundNotice, noticeErrorCategory, noticeSignature, parsePauseCommand,
  NOTICE_BACKOFF_STEPS_MS,
} from "../../senses/notice-guard"

const MIN = 60_000
const HOUR = 60 * MIN

describe("outbound notice guard", () => {
  let root: string
  const decide = (text: string, now: number, channel = "teams:friend-a") => evaluateOutboundNotice({ agentRoot: root, channel, text, now })
  beforeEach(() => { root = fs.mkdtempSync(path.join(os.tmpdir(), "notice-guard-")) })
  afterEach(() => { fs.rmSync(root, { recursive: true, force: true }) })

  it("normalizes away the parts that change between repeats", () => {
    expect(noticeSignature("Build 41 done at 12:03")).toBe(noticeSignature("build 42 done at 13:59"))
    expect(noticeSignature("run 3f2b8c1e-0000-4000-8000-123456789abc ok")).toBe(noticeSignature("run 3f2b8c1e-0000-4000-8000-123456789abd ok"))
    expect(noticeSignature("one thing")).not.toBe(noticeSignature("another thing"))
  })

  it("names error categories", () => {
    expect(noticeErrorCategory("HTTP 429: quota exceeded")).toBe("quota")
    expect(noticeErrorCategory("ENOENT: no such file")).toBe("missing_file")
    expect(noticeErrorCategory("wake timed out")).toBe("timeout")
    expect(noticeErrorCategory("all good")).toBeNull()
  })

  it("sends a first notice and drops the same one repeated inside the window", () => {
    expect(decide("Build 1 is ready", 0)).toEqual({ action: "send", text: "Build 1 is ready" })
    expect(decide("Build 2 is ready", 4 * MIN)).toEqual({ action: "suppress", reason: "duplicate" })
    // sliding: still suppressed 4 minutes after the last repeat
    expect(decide("Build 3 is ready", 8 * MIN)).toEqual({ action: "suppress", reason: "duplicate" })
  })

  it("lets a repeat through after the window, with a count of what was held back", () => {
    decide("Build 1 is ready", 0)
    decide("Build 2 is ready", MIN)
    decide("Build 3 is ready", 2 * MIN)
    expect(decide("Build 4 is ready", 20 * MIN)).toEqual({
      action: "send",
      text: "Build 4 is ready\n\n(2 similar notices were held back since the last one.)",
    })
    decide("Build 5 is ready", 21 * MIN)
    expect(decide("Build 6 is ready", 40 * MIN)).toEqual({ action: "send", text: "Build 6 is ready\n\n(1 similar notice was held back since the last one.)" })
  })

  it("never lets a steady nag loop stay silent for more than an hour", () => {
    let sent = 0
    for (let t = 0; t <= 3 * HOUR; t += 4 * MIN) if (decide("still waiting on you", t).action === "send") sent++
    expect(sent).toBe(4)
  })

  it("keeps different notices and different channels apart", () => {
    decide("Build 1 is ready", 0)
    expect(decide("Deploy finished", MIN).action).toBe("send")
    expect(decide("Build 1 is ready", MIN, "teams:friend-b").action).toBe("send")
  })

  it("backs a repeated error off 5m, 15m, 1h, 6h and makes a flood structurally impossible", () => {
    expect(NOTICE_BACKOFF_STEPS_MS).toEqual([5 * MIN, 15 * MIN, HOUR, 6 * HOUR])
    let sent = 0
    for (let i = 0; i < 120; i++) {
      const decision = decide(`429 quota exceeded (attempt ${i})`, i * 4 * MIN)
      if (decision.action === "send") sent++
    }
    // 120 notices over 8 hours (a 3,000-notice flood scales the same way): sent at 0m, 8m, 24m, 84m, 444m
    expect(sent).toBeLessThanOrEqual(5)
    expect(sent).toBeGreaterThanOrEqual(4)
  })

  it("reports the backoff reason and sends the count when the backoff step ends", () => {
    expect(decide("ENOENT: no such file 'a'", 0).action).toBe("send")
    expect(decide("ENOENT: no such file 'b'", MIN)).toEqual({ action: "suppress", reason: "backoff" })
    expect(decide("ENOENT: no such file 'c'", 2 * MIN)).toEqual({ action: "suppress", reason: "backoff" })
    expect(decide("ENOENT again", 6 * MIN)).toEqual({ action: "send", text: "ENOENT again\n\n(2 similar notices were held back since the last one.)" })
    // second step is 15m
    expect(decide("ENOENT again", 20 * MIN)).toEqual({ action: "suppress", reason: "backoff" })
    expect(decide("ENOENT again", 22 * MIN).action).toBe("send")
  })

  it("starts over once an error has been quiet long enough", () => {
    decide("wake timed out", 0)
    decide("wake timed out", MIN)
    expect(decide("wake timed out", 8 * HOUR)).toEqual({ action: "send", text: "wake timed out\n\n(1 similar notice was held back since the last one.)" })
    expect(decide("wake timed out", 8 * HOUR + MIN)).toEqual({ action: "suppress", reason: "backoff" })
  })

  it("holds every notice while paused, then sends again when the pause runs out", () => {
    expect(applyPauseCommand(root, { kind: "pause", durationMs: 2 * HOUR }, 0)).toBe("Paused for 2 hours. I won't send notices until then, or until you say /resume.")
    expect(decide("Build 1 is ready", MIN)).toEqual({ action: "hold", reason: "paused" })
    expect(decide("429 quota exceeded", HOUR)).toEqual({ action: "hold", reason: "paused" })
    expect(decide("Build 1 is ready", 2 * HOUR + 1).action).toBe("send")
    expect(decide("Build 1 is ready", 2 * HOUR + 2)).toEqual({ action: "suppress", reason: "duplicate" })
  })

  it("holds until /resume when the pause has no end", () => {
    expect(applyPauseCommand(root, { kind: "pause", durationMs: null }, 0)).toBe("Paused. I won't send notices until you say /resume.")
    expect(decide("x", 365 * 24 * HOUR).action).toBe("hold")
    expect(applyPauseCommand(root, { kind: "resume" }, 1)).toBe("Resumed. I'll send notices again.")
    expect(decide("x", 2).action).toBe("send")
  })

  it("describes pause lengths in plain units", () => {
    expect(applyPauseCommand(root, { kind: "pause", durationMs: 30 * MIN }, 0)).toContain("30 minutes")
    expect(applyPauseCommand(root, { kind: "pause", durationMs: MIN }, 0)).toContain("1 minute.")
    expect(applyPauseCommand(root, { kind: "pause", durationMs: HOUR }, 0)).toContain("1 hour.")
    expect(applyPauseCommand(root, { kind: "pause", durationMs: 24 * HOUR }, 0)).toContain("1 day.")
    expect(applyPauseCommand(root, { kind: "pause", durationMs: 72 * HOUR }, 0)).toContain("3 days")
  })

  it("reads pause and resume requests without a model", () => {
    expect(parsePauseCommand("/pause")).toEqual({ kind: "pause", durationMs: null })
    expect(parsePauseCommand("/pause 30m")).toEqual({ kind: "pause", durationMs: 30 * MIN })
    expect(parsePauseCommand("/pause for 2 hours")).toEqual({ kind: "pause", durationMs: 2 * HOUR })
    expect(parsePauseCommand("/pause 1d.")).toEqual({ kind: "pause", durationMs: 24 * HOUR })
    expect(parsePauseCommand("Stop checking until tomorrow")).toEqual({ kind: "pause", durationMs: null })
    expect(parsePauseCommand("stop checking in for 45 min!")).toEqual({ kind: "pause", durationMs: 45 * MIN })
    expect(parsePauseCommand("/resume")).toEqual({ kind: "resume" })
    expect(parsePauseCommand("Resume checking.")).toEqual({ kind: "resume" })
    expect(parsePauseCommand("start checking again")).toEqual({ kind: "resume" })
    expect(parsePauseCommand("please pause the build")).toBeNull()
    expect(parsePauseCommand("stop checkingthis")).toBeNull()
    expect(parsePauseCommand("how's it going?")).toBeNull()
  })

  it("starts fresh and says so when its state file is corrupt", () => {
    fs.mkdirSync(path.join(root, "state", "notices"), { recursive: true })
    fs.writeFileSync(path.join(root, "state", "notices", "guard.json"), "{ nope")
    expect(decide("hello", 0).action).toBe("send")
    expect(JSON.parse(fs.readFileSync(path.join(root, "state", "notices", "guard.json"), "utf-8")).entries).toBeTypeOf("object")
  })

  it("tolerates a state file of the wrong shape", () => {
    fs.mkdirSync(path.join(root, "state", "notices"), { recursive: true })
    fs.writeFileSync(path.join(root, "state", "notices", "guard.json"), JSON.stringify({ entries: 5, pause: "x" }))
    expect(decide("hello", 0).action).toBe("send")
    fs.writeFileSync(path.join(root, "state", "notices", "guard.json"), JSON.stringify({}))
    expect(decide("hello again", 1).action).toBe("send")
  })

  it("forgets entries older than a day", () => {
    decide("old news", 0)
    decide("other news", 25 * HOUR)
    const state = JSON.parse(fs.readFileSync(path.join(root, "state", "notices", "guard.json"), "utf-8"))
    expect(Object.keys(state.entries)).toHaveLength(1)
  })

  it("still decides when its state cannot be saved", () => {
    const blocked = path.join(root, "file")
    fs.writeFileSync(blocked, "")
    expect(evaluateOutboundNotice({ agentRoot: blocked, channel: "teams:x", text: "hi", now: 0 })).toEqual({ action: "send", text: "hi" })
  })

  it("uses the clock when none is given", () => {
    vi.spyOn(Date, "now").mockReturnValue(5 * HOUR)
    expect(evaluateOutboundNotice({ agentRoot: root, channel: "teams:x", text: "hi" }).action).toBe("send")
    applyPauseCommand(root, { kind: "pause", durationMs: MIN })
    expect(evaluateOutboundNotice({ agentRoot: root, channel: "teams:x", text: "hi" }).action).toBe("hold")
    vi.restoreAllMocks()
  })
})
