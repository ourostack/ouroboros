import { beforeEach, describe, expect, it, vi } from "vitest"

function defaultReadFileSync(filePath: any, _encoding?: any): string {
  const p = String(filePath)
  if (p.endsWith("SOUL.md")) return "mock soul"
  if (p.endsWith("IDENTITY.md")) return "mock identity"
  if (p.endsWith("LORE.md")) return "mock lore"
  if (p.endsWith("FRIENDS.md")) return "mock friends"
  if (p.endsWith("package.json")) return JSON.stringify({ name: "other" })
  return ""
}

vi.mock("fs", () => ({
  existsSync: vi.fn(),
  readFileSync: vi.fn(defaultReadFileSync),
  writeFileSync: vi.fn(),
  readdirSync: vi.fn(),
  mkdirSync: vi.fn(),
}))

vi.mock("child_process", () => ({
  execSync: vi.fn(),
  spawnSync: vi.fn(),
}))

vi.mock("../../repertoire/skills", () => ({
  listSkills: vi.fn(),
  loadSkill: vi.fn(),
}))

vi.mock("../../heart/identity", () => ({
  loadAgentConfig: vi.fn(() => ({
    name: "testagent",
    humanFacing: { provider: "minimax", model: "minimax-text-01" },
    agentFacing: { provider: "minimax", model: "minimax-text-01" },
  })),
  DEFAULT_AGENT_CONTEXT: { maxTokens: 80_000, contextMargin: 20 },
  getAgentName: vi.fn(() => "testagent"),
  getAgentRoot: vi.fn(() => "/mock/repo/testagent"),
  getRepoRoot: vi.fn(() => "/mock/repo"),
  resetIdentity: vi.fn(),
}))

vi.mock("../../heart/daemon/socket-client", () => ({
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-test-mock.sock",
  sendDaemonCommand: vi.fn().mockResolvedValue({ ok: true }),
  checkDaemonSocketAlive: vi.fn().mockResolvedValue(false),
  requestInnerWake: vi.fn().mockResolvedValue(null),
}))

const mockCreate = vi.fn()
vi.mock("openai", () => {
  class MockOpenAI {
    chat = { completions: { create: mockCreate } }
    responses = { create: vi.fn() }
    constructor(_opts?: any) {}
  }
  return { default: MockOpenAI, AzureOpenAI: MockOpenAI }
})

vi.mock("@anthropic-ai/sdk", () => {
  class MockAnthropic {
    messages = { create: vi.fn() }
    constructor(_opts?: any) {}
  }
  return { default: MockAnthropic }
})

vi.mock("../../mind/note-search", () => ({
  injectNoteSearchContext: vi.fn().mockResolvedValue(undefined),
}))

import * as fs from "fs"
import * as identity from "../../heart/identity"
import type { ChannelCallbacks } from "../../heart/core"
import { FLOW_TOOL_REFUSALS } from "../../repertoire/tools-flow"

function makeStream(chunks: any[]) {
  return { [Symbol.asyncIterator]: async function* () { for (const chunk of chunks) yield chunk } }
}

function callChunk(name: string, args: Record<string, unknown>, id: string) {
  return [{ choices: [{ delta: { tool_calls: [{ index: 0, id, function: { name, arguments: JSON.stringify(args) } }] } }] }]
}

function makeCallbacks(): ChannelCallbacks {
  return {
    onModelStart: vi.fn(), onModelStreamStart: vi.fn(), onTextChunk: vi.fn(), onReasoningChunk: vi.fn(),
    onToolStart: vi.fn(), onToolEnd: vi.fn(), onError: vi.fn(), onClearText: vi.fn(), flushNow: vi.fn(),
  }
}

const toolNames = (callIndex: number): string[] => (mockCreate.mock.calls[callIndex][0].tools ?? []).map((tool: any) => tool.function.name)

describe("the tool catalog in runAgent", () => {
  let runAgent: typeof import("../../heart/core").runAgent

  beforeEach(async () => {
    vi.resetModules()
    vi.mocked(fs.readFileSync).mockImplementation(defaultReadFileSync)
    mockCreate.mockReset()
    vi.mocked(identity.loadAgentConfig).mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "minimax-text-01" },
      agentFacing: { provider: "minimax", model: "minimax-text-01" },
    } as any)
    const config = await import("../../heart/config")
    config.resetConfigCache()
    config.patchRuntimeConfig({ providers: { minimax: { apiKey: "test-key", model: "test-model" } } })
    runAgent = (await import("../../heart/core")).runAgent
  })

  const run = async (messages: any[]) => runAgent(messages, makeCallbacks(), "cli", undefined, { toolContext: { signin: async () => undefined } })

  it("holds back doors whose card isn't eager, loads them through find_tools, and advertises them on the next step", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("find_tools", { query: "spawn a coding agent" }, "f1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("coding_status", {}, "c1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ready", intent: "complete" }, "s1")))
    const messages: any[] = [{ role: "user", content: "delegate this" }]
    const result = await run(messages)
    expect(result.outcome).toBe("settled")
    const first = toolNames(0)
    expect(first).toContain("find_tools")
    expect(first).toContain("shell")
    expect(first).not.toContain("coding_spawn")
    const second = toolNames(1)
    expect(second).toContain("coding_spawn")
    expect(second.indexOf("coding_spawn")).toBeGreaterThan(second.indexOf("find_tools"))
    const found = messages.find((message) => message.role === "tool" && message.tool_call_id === "f1")
    expect(found.content).toContain("coding_spawn")
  })

  describe("a settle straight after a search that led to nothing", () => {
    const search = (id: string) => makeStream(callChunk("find_tools", { query: "thermostat home climate control" }, id))
    const politeNo = (id: string) => makeStream(callChunk("settle", { answer: "i can't do that one; i have no thermostat tool", intent: "complete" }, id))
    const asked = (call: number) => JSON.stringify(mockCreate.mock.calls[call]![0].messages).includes("blocked-without-report")
    const thermostat = () => [{ role: "user", content: "please set the living room thermostat to 68 degrees" }]

    it("asks once for a report, though the settle says complete, then sends the same answer", async () => {
      mockCreate.mockReturnValueOnce(search("f1")).mockReturnValueOnce(politeNo("s1")).mockReturnValueOnce(politeNo("s2"))
      const messages: any[] = thermostat()
      expect((await run(messages)).outcome).toBe("settled")
      expect(mockCreate).toHaveBeenCalledTimes(3)
      expect(asked(2)).toBe(true)
      expect(messages.filter((message) => message.role === "tool" && message.content === "(delivered)")).toHaveLength(1)
    })

    it("doesn't ask when a tool ran after the search", async () => {
      mockCreate.mockReturnValueOnce(search("f1")).mockReturnValueOnce(makeStream(callChunk("coding_status", {}, "c1"))).mockReturnValueOnce(makeStream(callChunk("settle", { answer: "nothing is running", intent: "complete" }, "s1")))
      expect((await run(thermostat())).outcome).toBe("settled")
      expect(mockCreate).toHaveBeenCalledTimes(3)
    })

    // 2026-12-24: the Butler answered in plain text, with no search and no settle, so nothing asked him for the report.
    const offer = "i can't do that one. if you want a thermostat tool added to my kit, tell me and i'll file the request."
    const plain = (content: string) => makeStream([{ choices: [{ delta: { content } }] }])
    const delivered = (messages: any[]) => messages.filter((message) => message.role === "assistant" && !message.tool_calls?.length).map((message) => message.content)

    it("sends back a plain-text answer that offers a report, once, and keeps only the answer that went out", async () => {
      mockCreate.mockReturnValueOnce(plain(offer)).mockReturnValueOnce(plain(offer))
      const messages: any[] = thermostat()
      await run(messages)
      expect(mockCreate).toHaveBeenCalledTimes(2)
      expect(JSON.stringify(mockCreate.mock.calls[1]![0].messages)).toContain("filing needs nobody's go")
      expect(delivered(messages)).toEqual([offer])
    })

    it("sends back a settle that offers a report", async () => {
      mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: offer, intent: "complete" }, "s1"))).mockReturnValueOnce(politeNo("s2"))
      expect((await run(thermostat())).outcome).toBe("settled")
      expect(mockCreate).toHaveBeenCalledTimes(2)
      expect(JSON.stringify(mockCreate.mock.calls[1]![0].messages)).toContain("filing needs nobody's go")
    })

    it("asks for a report when a plain-text no follows a search that led to nothing", async () => {
      mockCreate.mockReturnValueOnce(search("f1")).mockReturnValueOnce(plain("i have no thermostat tool.")).mockReturnValueOnce(plain("i have no thermostat tool."))
      await run(thermostat())
      expect(mockCreate).toHaveBeenCalledTimes(3)
      expect(asked(2)).toBe(true)
    })

    // The Butler's own words, from release tests on 2026-12-24 and 2026-12-25.
    it.each([
      "I can't set the thermostat. I have no tool for it, because my work is media, books and the server. If you want me to handle the thermostat in future, that would need a new tool.",
      "i can't do that one. i have no thermostat or home-climate controls, only the media server, books and the downloads.",
      "i can't do that one: i have no thermostat control, only the media server (shows, films, books and the downloads behind them).",
      "I don't have a tool that reaches the thermostat.",
      "i can't set the thermostat. i run the media server (shows, films, books) and have no tool for the thermostat or anything else in the house.",
      "I lack any heating controls.",
    ])("asks for the search and the report when he says he has no tool: %s", async (answer) => {
      mockCreate.mockReturnValueOnce(plain(answer)).mockReturnValueOnce(plain(answer))
      const messages: any[] = thermostat()
      await run(messages)
      expect(mockCreate).toHaveBeenCalledTimes(2)
      expect(JSON.stringify(mockCreate.mock.calls[1]![0].messages)).toContain("your answer says you have no tool for this")
      expect(delivered(messages)).toEqual([answer])
    })

    // 2026-12-25: told to search first, the Butler searched, found nothing that fits and said no again; that answer went out.
    it("asks for the report after the search it asked for led to nothing, then lets the answer out", async () => {
      const no = () => plain("i have no thermostat tool.")
      const blocked = (id: string) => makeStream(callChunk("settle", { answer: "i can't do that one", intent: "blocked" }, id))
      mockCreate.mockReturnValueOnce(no()).mockReturnValueOnce(search("f1")).mockReturnValueOnce(blocked("s1")).mockReturnValueOnce(blocked("s2"))
      expect((await run(thermostat())).outcome).toBe("blocked")
      expect(mockCreate).toHaveBeenCalledTimes(4)
      expect(JSON.stringify(mockCreate.mock.calls[1]![0].messages)).toContain("if you haven't searched find_tools")
      expect(JSON.stringify(mockCreate.mock.calls[3]![0].messages)).toContain("that is a missing tool: call report_failure now")
    })

    it("lets the answer out when the search it asked for led to a tool that ran", async () => {
      mockCreate.mockReturnValueOnce(plain("i have no tool for that.")).mockReturnValueOnce(search("f1")).mockReturnValueOnce(makeStream(callChunk("coding_status", {}, "c1"))).mockReturnValueOnce(politeNo("s1"))
      await run(thermostat())
      expect(mockCreate).toHaveBeenCalledTimes(4)
    })

    it("names the empty search even when the settle says blocked", async () => {
      mockCreate.mockReturnValueOnce(search("f1")).mockReturnValueOnce(makeStream(callChunk("settle", { answer: "i can't do that one", intent: "blocked" }, "s1"))).mockReturnValueOnce(politeNo("s2"))
      await run(thermostat())
      expect(JSON.stringify(mockCreate.mock.calls[2]![0].messages)).toContain("nothing fit")
    })

    it.each(["I have no idea. The tools are in the shed.", "I have no news yet.", "You don't have a tool for that, do you?"])("lets %s through", async (answer) => {
      mockCreate.mockReturnValueOnce(plain(answer))
      await run([{ role: "user", content: "hm?" }])
      expect(mockCreate).toHaveBeenCalledTimes(1)
    })

    it("lets an ordinary plain-text answer through, and one that already filed", async () => {
      mockCreate.mockReturnValueOnce(plain("The report's file is on the shelf."))
      await run([{ role: "user", content: "where is it?" }])
      expect(mockCreate).toHaveBeenCalledTimes(1)
      mockCreate.mockReset()
      mockCreate.mockReturnValueOnce(makeStream(callChunk("report_failure", { owner_words: "set the thermostat", tried: "nothing fits", error: "no such tool" }, "r1"))).mockReturnValueOnce(plain("I filed it. I can report back when it's fixed."))
      await run(thermostat())
      expect(mockCreate).toHaveBeenCalledTimes(2)
    })

    it("says what it saw", () => {
      expect(FLOW_TOOL_REFUSALS.settleSearchedWithoutReport).toContain("you searched for a tool")
    })

    it("offers report_failure from the first step, with no search needed", async () => {
      mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
      await run(thermostat())
      expect(toolNames(0)).toContain("report_failure")
      expect(toolNames(0)).not.toContain("failure_reports")
    })
  })

  it("runs a held-back door called by name and keeps it loaded", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("coding_status", {}, "c1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    const messages: any[] = [{ role: "user", content: "status?" }]
    await run(messages)
    expect(toolNames(0)).not.toContain("coding_status")
    expect(messages.find((message) => message.tool_call_id === "c1").content).not.toContain("was not advertised")
    expect(toolNames(1)).toContain("coding_status")
  })

  it("still refuses a call to a tool that isn't selected at all", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("no_such_tool", {}, "c1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    await run([{ role: "user", content: "x" }])
    expect(JSON.stringify(mockCreate.mock.calls[1][0].messages)).toContain("was not advertised")
  })

  it("loads the tools a skill declares when the skill loads", async () => {
    const skills = await import("../../repertoire/skills")
    vi.mocked(skills.loadSkill).mockReturnValue("---\nname: delegating\ntools: [coding_spawn, not_a_tool]\n---\nsteps")
    mockCreate.mockReturnValueOnce(makeStream(callChunk("load_skill", { name: "delegating" }, "l1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    const messages: any[] = [{ role: "user", content: "delegate this" }]
    await run(messages)
    expect(toolNames(0)).not.toContain("coding_spawn")
    expect(toolNames(1)).toContain("coding_spawn")
    const loaded = messages.find((message) => message.tool_call_id === "l1").content
    expect(loaded).toContain("steps")
    expect(loaded).toContain("- coding_spawn(")
    expect(loaded.slice(loaded.indexOf("loaded;"))).not.toContain("not_a_tool")
  })

  it("loads a skill's tools once when the skill loads twice", async () => {
    const skills = await import("../../repertoire/skills")
    vi.mocked(skills.loadSkill).mockReturnValue("---\ntools: [coding_spawn]\n---\nsteps")
    mockCreate.mockReturnValueOnce(makeStream(callChunk("load_skill", { name: "delegating" }, "l1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("load_skill", { name: "delegating" }, "l2")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    await run([{ role: "user", content: "delegate this" }])
    expect(toolNames(2).filter((name) => name === "coding_spawn")).toHaveLength(1)
  })

  it("leaves a skill's reply alone when it declares no tools", async () => {
    const skills = await import("../../repertoire/skills")
    vi.mocked(skills.loadSkill).mockReturnValue("just steps")
    mockCreate.mockReturnValueOnce(makeStream(callChunk("load_skill", { name: "plain" }, "l1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    const messages: any[] = [{ role: "user", content: "x" }]
    await run(messages)
    expect(messages.find((message) => message.tool_call_id === "l1").content).toBe("just steps")
  })

  it("keeps a door loaded that an earlier turn found but never called", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    await run([
      { role: "user", content: "earlier" },
      { role: "assistant", content: null, tool_calls: [{ id: "f0", type: "function", function: { name: "find_tools", arguments: "{\"query\":\"select:coding_spawn\"}" } }] },
      { role: "tool", tool_call_id: "f0", content: "loaded; callable on your next step:\n- coding_spawn(): spawn" },
      { role: "user", content: "again" },
    ])
    expect(toolNames(0)).toContain("coding_spawn")
  })

  it("keeps a deferred tool loaded when the conversation already called it", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    await run([
      { role: "user", content: "earlier" },
      { role: "assistant", content: null, tool_calls: [{ id: "h1", type: "function", function: { name: "coding_status", arguments: "{}" } }] },
      { role: "tool", tool_call_id: "h1", content: "none" },
      { role: "user", content: "again" },
    ])
    expect(toolNames(0)).toContain("coding_status")
  })

  it("answers an unmatched query with guidance and loads nothing", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("find_tools", { query: "zzzz" }, "f1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    // The search found nothing, so the first settle is asked once about a report.
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s2")))
    const messages: any[] = [{ role: "user", content: "x" }]
    expect((await run(messages)).outcome).toBe("settled")
    expect(messages.find((message) => message.tool_call_id === "f1").content).toContain("no matching tools")
    expect(toolNames(1)).not.toContain("coding_spawn")
  })

  it("hands back the skill section that documents a job no held-back door does, with how to open the skill", async () => {
    const skills = await import("../../repertoire/skills")
    vi.mocked(skills.listSkills).mockReturnValue(["shelf-keeping"])
    const skillFile = "/mock/repo/testagent/skills/shelf-keeping.md"
    vi.mocked(fs.existsSync).mockImplementation((p: any) => String(p) === skillFile)
    vi.mocked(fs.readFileSync).mockImplementation((p: any, e?: any) => String(p) === skillFile
      ? "# Shelf keeping\n\nUse this when someone asks about the library or an almanac.\n\n```\n/bundle/shelf/shelf <command>\n```\n\n## A bad copy already in the library\n\n`shelf library remove <id>` takes it out, backed up first.\n"
      : defaultReadFileSync(p, e))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("find_tools", { query: "delete book from library" }, "f1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("find_tools", { query: "spawn a coding agent, remove from library" }, "f2")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("find_tools", { query: "shelf almanac" }, "f3")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    const messages: any[] = [{ role: "user", content: "get rid of the old copy" }]
    await run(messages)
    const alone = messages.find((message) => message.tool_call_id === "f1").content as string
    expect(alone).not.toContain("no matching tools")
    expect(alone).toContain("skill shelf-keeping documents this")
    expect(alone).toContain("shelf library remove <id>")
    expect(alone).toContain("its commands run as: /bundle/shelf/shelf <command>")
    // load_skill is offered on this turn, so the reply names it rather than a file path.
    expect(alone).toContain("load_skill shelf-keeping")
    const both = messages.find((message) => message.tool_call_id === "f2").content as string
    expect(both.startsWith("loaded; callable on your next step:")).toBe(true)
    expect(both).toContain("coding_spawn")
    expect(both).toContain("skill shelf-keeping documents this")
    expect(toolNames(2)).toContain("coding_spawn")
    // No held-back door answers this one at all; the skill still does.
    const skillOnly = messages.find((message) => message.tool_call_id === "f3").content as string
    expect(skillOnly.startsWith("no held-back tool matched (")).toBe(true)
    expect(skillOnly).toContain("skill shelf-keeping documents this")
    // The skill answered the last search, so the settle after it isn't asked for a missing-tool report.
    expect(JSON.stringify(mockCreate.mock.calls.map((call) => call[0].messages))).not.toContain("blocked-without-report")
  })

  it("loads a tool only once across repeated selects", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("find_tools", { query: "select:coding_status" }, "f2")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("find_tools", { query: "select:coding_status" }, "f3")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("coding_status", {}, "c1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    const messages: any[] = [{ role: "user", content: "x" }]
    expect((await run(messages)).outcome).toBe("settled")
    expect(toolNames(2).filter((name) => name === "coding_status")).toHaveLength(1)
  })

  it("never defers when tools are hard-disabled", async () => {
    mockCreate.mockReturnValueOnce(makeStream([{ choices: [{ delta: { content: "ok" } }] }]))
    await runAgent([{ role: "user", content: "x" }], makeCallbacks(), "cli", undefined, { hardDisableTools: true, toolContext: { signin: async () => undefined } })
    expect(toolNames(0)).not.toContain("find_tools")
  })

  it("keeps a required tool loaded so its requirement can be met", async () => {
    mockCreate.mockReturnValueOnce(makeStream(callChunk("coding_status", {}, "c1")))
    mockCreate.mockReturnValueOnce(makeStream(callChunk("settle", { answer: "ok", intent: "complete" }, "s1")))
    await runAgent([{ role: "user", content: "x" }], makeCallbacks(), "cli", undefined, {
      requiredToolCalls: { names: ["coding_status"], retryMessage: "unused" },
      toolContext: { signin: async () => undefined },
    } as any)
    expect(toolNames(0)).toContain("coding_status")
  })
})
