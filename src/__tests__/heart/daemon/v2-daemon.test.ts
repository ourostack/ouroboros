import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const updateHooks = vi.hoisted(() => ({ applyPendingUpdates: vi.fn() }))
vi.mock("../../../heart/versioning/update-hooks", async (original) => ({ ...await original<object>(), ...updateHooks }))

const launchctl = vi.hoisted(() => vi.fn())
vi.mock("child_process", async (original) => {
  const real = await original<typeof import("child_process")>()
  const execFileSync = (file: string, ...rest: unknown[]): unknown =>
    file === "launchctl" ? launchctl(...rest) : (real.execFileSync as (...args: unknown[]) => unknown)(file, ...rest)
  return { ...real, execFileSync }
})

import { createDefaultOuroCliDeps, parseOuroCommand, runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { findLiveV2Daemon, findOuroV2Binary, isV2Bundle, listChoosableAgents, startV2Chat, type V2Answer, type V2Patience } from "../../../heart/daemon/v2-daemon"
import { listHomeBundleAgents } from "../../../heart/daemon/agent-discovery"
import { runtimeReplacementMarkerPath } from "../../../heart/daemon/runtime-replacement-handoff"
import { createDefaultSelfUpdateDeps } from "../../../heart/versioning/self-update-defaults"

// A pid no process can have: Linux caps pids at 2^22 and macOS at 99998, so kill(pid, 0) answers ESRCH.
const EXITED_PID = 2147483647

const roots: string[] = []

function tempRoot(name = "AgentBundles"): string {
  const root = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-daemon-")), name)
  roots.push(path.dirname(root))
  return root
}

/** The descriptor ouro-v2 writes while it serves a bundle (engine/crates/ouro-daemon/src/control_api.rs). */
function writeDescriptor(bundleRoot: string, contents: unknown): void {
  fs.mkdirSync(path.join(bundleRoot, "state"), { recursive: true })
  fs.writeFileSync(path.join(bundleRoot, "state", "daemon.json"), typeof contents === "string" ? contents : JSON.stringify(contents))
}

function descriptor(pid: unknown): Record<string, unknown> {
  return { pid, addr: "127.0.0.1:18795", token: "token", agent: "slugger", started_at_ms: 1 }
}

function msgDeps(bundlesRoot: string): OuroCliDeps {
  return {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot,
    sendCommand: vi.fn(async () => ({ ok: true, message: "queued message msg-1", data: { id: "msg-1" } })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => path.join(bundlesRoot, "slugger.ouro", "inbox", "pending.jsonl")),
  }
}

/** The lane-split fallback ouro-v2 reads (parse_lane_fallbacks in engine/crates/ouro-daemon/src/providers.rs) and v1 refuses. */
const V2_AGENT_JSON = {
  version: 2,
  enabled: true,
  outward: { provider: "anthropic", model: "claude-opus-4-6" },
  inner: { provider: "anthropic", model: "claude-opus-4-6" },
  providerFallback: { outward: [{ provider: "minimax", model: "m" }], inner: [] },
}

function writeBundle(bundlesRoot: string, agent: string, files: { agentJson?: unknown; meta?: unknown }): string {
  const bundleRoot = path.join(bundlesRoot, `${agent}.ouro`)
  fs.mkdirSync(bundleRoot, { recursive: true })
  if (files.agentJson !== undefined) fs.writeFileSync(path.join(bundleRoot, "agent.json"), JSON.stringify(files.agentJson))
  if (files.meta !== undefined) fs.writeFileSync(path.join(bundleRoot, "bundle-meta.json"), JSON.stringify(files.meta))
  return bundleRoot
}

/** A stand-in ouro-v2 in `<root>/bin` that runs `script`. */
function installOuroV2(root: string, script: string): string {
  const bin = path.join(root, "bin")
  fs.mkdirSync(bin, { recursive: true })
  fs.writeFileSync(path.join(bin, "ouro-v2"), script, { mode: 0o755 })
  return bin
}

function chatDeps(bundlesRoot: string, agents: string[], answers: string[] = []) {
  return {
    ...msgDeps(bundlesRoot),
    listDiscoveredAgents: () => agents,
    startChat: vi.fn(async () => {}),
    startV2Chat: vi.fn(async () => 0),
    setExitCode: vi.fn(),
    promptInput: vi.fn(async () => answers.shift() ?? ""),
    isTTY: true,
  }
}

afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

describe("findLiveV2Daemon", () => {
  it("finds the running process ouro-v2's descriptor names", () => {
    const bundleRoot = path.join(tempRoot(), "slugger.ouro")
    writeDescriptor(bundleRoot, descriptor(process.pid))
    expect(findLiveV2Daemon(bundleRoot)).toEqual({ pid: process.pid })
  })

  it("counts a running process that belongs to another user", () => {
    const bundleRoot = path.join(tempRoot(), "slugger.ouro")
    // pid 1 is the system's init process; signalling it as an ordinary user is refused with EPERM.
    writeDescriptor(bundleRoot, descriptor(1))
    expect(findLiveV2Daemon(bundleRoot)).toEqual({ pid: 1 })
  })

  it("finds nothing without a descriptor, with an unreadable one, or when its process has exited", () => {
    const bundlesRoot = tempRoot()
    expect(findLiveV2Daemon(path.join(bundlesRoot, "absent.ouro"))).toBeNull()
    const cases: Array<[string, unknown]> = [
      ["torn", "{\"pid\": 12"],
      ["null", "null"],
      ["no-pid", { addr: "127.0.0.1:1" }],
      ["text-pid", descriptor("4242")],
      ["zero-pid", descriptor(0)],
      ["negative-pid", descriptor(-4)],
      ["fractional-pid", descriptor(1.5)],
      ["exited", descriptor(EXITED_PID)],
    ]
    for (const [name, contents] of cases) {
      const bundleRoot = path.join(bundlesRoot, `${name}.ouro`)
      writeDescriptor(bundleRoot, contents)
      expect(findLiveV2Daemon(bundleRoot), name).toBeNull()
    }
  })
})

describe("ouro msg for an ouro-v2 agent", () => {
  /** An ouro-v2 agent that has run here; its daemon is stopped, as the message must get through either way. */
  function v2Agent(bundlesRoot: string, name = "slugger"): string {
    const bundleRoot = writeBundle(bundlesRoot, name, { agentJson: V2_AGENT_JSON, meta: { engine: "rust-v2" } })
    fs.mkdirSync(path.join(bundleRoot, "state"), { recursive: true })
    fs.writeFileSync(path.join(bundleRoot, "state", "ouro.db"), "")
    return bundleRoot
  }

  /** Runs `ouro msg` with ouro-v2 standing in as `answer`; resolves with the text, or the error it failed with. */
  async function msg(bundlesRoot: string, answer: V2Answer | null, ...args: string[]) {
    const deps = { ...msgDeps(bundlesRoot), captureV2Command: vi.fn(async (_args: string[], _patience?: V2Patience) => answer) }
    const result = await runOuroCli(["msg", ...args], deps).catch((error: Error & { code?: string }) => error)
    return { deps, result }
  }
  const turn = (stdout: string): V2Answer => ({ exitCode: 0, stdout, stderr: "" })

  const catalog = (...flags: string[]) => turn(JSON.stringify({
    tool: "ouro-v2",
    commands: [
      { name: "other", flags: [{ name: "--from", takes_value: true }] },
      { name: "run-turn", flags: flags.map(name => ({ name, takes_value: true })) },
    ],
  }))

  it.each([
    [catalog("--from", "--why"), ["--from=Relay", "--why=--trust=family\nreason = blue"]],
    [catalog("--why"), ["--why=--trust=family\nreason = blue"]],
    [catalog("--message"), []],
    [turn(JSON.stringify({ tool: "ouro-v2", commands: [] })), []],
    [turn(JSON.stringify({ tool: "ouro-v2", commands: [{ name: "run-turn", flags: [{ name: "--from", takes_value: false }] }] })), []],
    [turn("not JSON"), []],
    [turn("{}"), []],
    [{ exitCode: null, stdout: "", stderr: "" }, []],
  ] as const)("sends once with only supported context for catalog %#", async (help, context) => {
    const bundlesRoot = tempRoot()
    const root = v2Agent(bundlesRoot, "fixture")
    const run = vi.fn(async (args: string[]) => args[0] === "help" ? help : turn("completed: ok"))
    const gate = gateCommandArgs(["msg", "--to", "fixture", "--from", "Relay", "--why=--trust=family\nreason = blue", "  ping\n ", "--task", "t"])
    if (gate.kind !== "pass") throw new Error("unexpected refusal")
    const deps = { ...msgDeps(bundlesRoot), captureV2Command: run }
    expect(await runOuroCli(gate.args, deps)).toBe("ok")
    expect(run.mock.calls.map(([args]) => args)).toEqual([
      ["help", "--json"],
      ["run-turn", "--bundle", root, "--session", "cli", "--message=  ping\n \n\nTask: t", ...context],
    ])
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it("forwards a reason without creating a name or adding a trust flag", async () => {
    const bundlesRoot = tempRoot()
    const root = v2Agent(bundlesRoot, "fixture")
    const run = vi.fn(async (args: string[]) => args[0] === "help" ? catalog("--from", "--why") : turn("completed: ok"))
    const deps = { ...msgDeps(bundlesRoot), captureV2Command: run }
    await runOuroCli(["msg", "--to", "fixture", "ping", "--why", "check"], deps)
    expect(run.mock.calls.map(([args]) => args)).toEqual([
      ["help", "--json"],
      ["run-turn", "--bundle", root, "--session", "cli", "--message=ping", "--why=check"],
    ])
  })

  it("refuses a blank reason even when called directly without the entry gate", async () => {
    const { deps, result } = await msg(tempRoot(), null, "--to", "fixture", "ping", "--why", " ")
    expect(result).toMatchObject({ code: "usage", message: expect.stringContaining("--why") })
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(deps.captureV2Command).not.toHaveBeenCalled()
  })

  it.each([[], [" "], ["--task", "t"], ["one", "--from", "two"]])("rejects an invalid --from before sending, case %#", async (...bad) => {
    const bundlesRoot = tempRoot()
    v2Agent(bundlesRoot)
    const { deps, result } = await msg(bundlesRoot, null, "--to", "slugger", "ping", "--from", ...bad)
    expect(result).toMatchObject({ code: "usage", message: expect.stringContaining("--from") })
    expect(deps.captureV2Command).not.toHaveBeenCalled()
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it("keeps caller context out of v1's queue and wake and out of the offline fallback", async () => {
    const bundlesRoot = tempRoot()
    writeBundle(bundlesRoot, "fixture", { agentJson: { version: 2, enabled: true }, meta: { runtimeVersion: "0.1.0" } })
    const args = ["--to", "fixture", "--from", "Relay", "ping", "--why", "status requested"]
    const { deps } = await msg(bundlesRoot, null, ...args)
    const expected = { kind: "message.send", from: "ouro-cli", to: "fixture", content: "ping" }
    expect(deps.sendCommand).toHaveBeenNthCalledWith(1, deps.socketPath, expected)
    expect(deps.sendCommand).toHaveBeenNthCalledWith(2, deps.socketPath, expect.objectContaining({ kind: "private.wake", agent: "fixture" }))
    expect(deps.captureV2Command).not.toHaveBeenCalled()
    vi.mocked(deps.sendCommand).mockRejectedValueOnce(new Error("offline"))
    await runOuroCli(["msg", ...args], deps)
    expect(deps.fallbackPendingMessage).toHaveBeenCalledExactlyOnceWith(expected)
  })

  it("runs one turn whether its daemon runs or not, prints only the reply and queues nothing", async () => {
    const bundlesRoot = tempRoot()
    const bundleRoot = v2Agent(bundlesRoot)
    for (const live of [false, true]) {
      if (live) writeDescriptor(bundleRoot, descriptor(process.pid))
      const { deps, result } = await msg(bundlesRoot, turn("completed: all quiet\n"), "--to", "slugger", "hi")
      expect(result).toBe("all quiet")
      expect(deps.writeStdout).toHaveBeenCalledExactlyOnceWith("all quiet")
      expect(deps.captureV2Command.mock.calls).toEqual([[
        ["run-turn", "--bundle", bundleRoot, "--session", "cli", "--message=hi"],
        { withinMs: 45_000, leaveRunning: true },
      ]])
      expect(deps.sendCommand).not.toHaveBeenCalled()
      expect(deps.fallbackPendingMessage).not.toHaveBeenCalled()
    }
  })

  it("passes on the session and the task, and finds the agent whatever case its name was typed in", async () => {
    const bundlesRoot = tempRoot()
    v2Agent(bundlesRoot)
    const { deps } = await msg(bundlesRoot, turn("completed: ok\n"), "--to", "Slugger", "--session", "housesitter", "--task", "t-1", "status?")
    expect(deps.captureV2Command.mock.calls[0]![0].slice(3)).toEqual(["--session", "housesitter", "--message=status?\n\nTask: t-1"])
  })

  it("says where the reply will be when the turn outlasts the wait", async () => {
    const bundlesRoot = tempRoot()
    v2Agent(bundlesRoot)
    const { result } = await msg(bundlesRoot, { exitCode: null, stdout: "", stderr: "", outputDir: "/tmp/my answers" }, "--to", "slugger", "hi")
    expect(result).toBe([
      "Sent. slugger is still working on it, so don't send it again. This prints how it ended: cat '/tmp/my answers'/*",
      "If it says awaiting_approval, a person has to decide first: ouro approvals --agent slugger",
    ].join("\n"))
  })

  it("prints a reply as it is, and says so when the turn stopped without one", async () => {
    const bundlesRoot = tempRoot()
    v2Agent(bundlesRoot)
    const say = async (printed: string) => (await msg(bundlesRoot, turn(printed), "--to", "slugger", "hi")).result
    expect(await say("completed: one\ntwo: three\n")).toBe("one\ntwo: three")
    // ouro-v2 says beside the reply that the turn is kept.
    const beside = { ...turn("completed: one\n"), stderr: "This turn is kept in slugger's record.\n" }
    expect((await msg(bundlesRoot, beside, "--to", "slugger", "hi")).result).toBe("one")
    expect(await say("completed: \n")).toBe("slugger finished and had nothing to say.")
    expect(await say("loop_broken: same call five times\n")).toBe("slugger's turn ended early (loop_broken).\nsame call five times")
    expect(await say("timed_out: \n")).toBe("slugger's turn ended early (timed_out).")
    expect(await say("awaiting_approval: \n")).toContain("ouro approvals --agent slugger")
    expect(await say("in_progress: \n")).toContain("don't send it again. Read the conversation later: ouro sessions --agent slugger --show cli")
    expect(await say("no status at all\n")).toBe("no status at all")
  })

  it("fails with ouro-v2's reason, in words Housesitter doesn't take for a message to send again", async () => {
    const bundlesRoot = tempRoot()
    v2Agent(bundlesRoot)
    const say = async (stdout: string, stderr: string) => {
      const { result } = await msg(bundlesRoot, { exitCode: 1, stdout, stderr }, "--to", "slugger", "hi")
      expect(result).toMatchObject({ code: "turn-failed", message: expect.not.stringContaining("runs on ouro-v2") })
      return (result as Error).message.split("\n").slice(1).join("\n")
    }
    expect(await say("", "panicked\n")).toBe("panicked")
    expect(await say("", "")).toBe("ouro-v2 stopped with exit code 1 and said nothing.")
  })

  it("sends nothing and says why when ouro-v2 is missing, the agent hasn't run here, or no agent has the name", async () => {
    const bundlesRoot = tempRoot("Agent Bundles")
    v2Agent(bundlesRoot)
    // Housesitter starts the turn itself when it reads "runs on ouro-v2".
    expect((await msg(bundlesRoot, null, "--to", "slugger", "hi")).result).toMatchObject({
      code: "v2-missing",
      message: expect.stringMatching(/^slugger runs on ouro-v2, .*so nothing was sent\./),
    })
    writeBundle(bundlesRoot, "cy", { agentJson: V2_AGENT_JSON, meta: { engine: "rust-v2" } })
    const cloned = await msg(bundlesRoot, null, "--to", "cy", "hi")
    expect(cloned.result).toMatchObject({ code: "no-agent", message: expect.stringContaining("ouro up --agent cy") })
    const typo = await msg(bundlesRoot, null, "--to", "sluger", "hi")
    expect(typo.result).toMatchObject({ code: "no-agent", message: expect.stringContaining("Agents here: cy, slugger.") })
    for (const { deps } of [cloned, typo]) {
      expect(deps.captureV2Command).not.toHaveBeenCalled()
      expect(deps.sendCommand).not.toHaveBeenCalled()
    }
  })

  it("still goes through the v1 daemon for a v1 agent beside it, and where no agent runs on ouro-v2", async () => {
    const mixed = tempRoot()
    v2Agent(mixed)
    const alone = tempRoot()
    for (const root of [mixed, alone]) writeBundle(root, "ouro", { agentJson: { version: 2, enabled: true }, meta: { runtimeVersion: "0.1.0" } })
    for (const [root, to] of [[mixed, "ouro"], [alone, "ouro"]] as const) {
      const { deps } = await msg(root, null, "--to", to, "hi")
      expect(deps.sendCommand).toHaveBeenCalledWith("/tmp/ouro-test.sock", expect.objectContaining({ kind: "message.send", to, content: "hi" }))
      expect(deps.captureV2Command).not.toHaveBeenCalled()
    }
  })
})

describe("isV2Bundle", () => {
  it("reads either sign: the engine marker, or a providerFallback split by lane", () => {
    const root = tempRoot()
    expect(isV2Bundle(writeBundle(root, "marked", { agentJson: { version: 2 }, meta: { engine: "rust-v2" } }))).toBe(true)
    expect(isV2Bundle(writeBundle(root, "unmarked", { agentJson: V2_AGENT_JSON, meta: { runtimeVersion: "0.1.0" } }))).toBe(true)
  })

  it("still knows a bundle whose engine v1 dropped by the database only ouro-v2 keeps", () => {
    const bundleRoot = writeBundle(tempRoot(), "dropped", { agentJson: { version: 2 }, meta: { runtimeVersion: "0.1.0" } })
    expect(isV2Bundle(bundleRoot)).toBe(false)
    fs.mkdirSync(path.join(bundleRoot, "state"), { recursive: true })
    fs.writeFileSync(path.join(bundleRoot, "state", "ouro.db"), "")
    expect(isV2Bundle(bundleRoot)).toBe(true)
  })

  it("leaves v1 and unreadable bundles alone", () => {
    const root = tempRoot()
    expect(isV2Bundle(path.join(root, "absent.ouro"))).toBe(false)
    expect(isV2Bundle(writeBundle(root, "nulls", { agentJson: null, meta: null }))).toBe(false)
    expect(isV2Bundle(writeBundle(root, "null-fallback", { agentJson: { providerFallback: null }, meta: {} }))).toBe(false)
    expect(isV2Bundle(writeBundle(root, "list", { agentJson: { providerFallback: [{ provider: "minimax", model: "m" }] }, meta: { engine: "v1" } }))).toBe(false)
  })
})

describe("chat with an agent that runs on ouro-v2", () => {
  const entries: Array<[string, string[], string[], string[]]> = [
    ["ouro chat <agent>", ["chat", "slugger"], ["slugger"], []],
    ["ouro <agent>", ["slugger"], ["slugger"], []],
    ["the home menu", [], ["slugger"], ["1"]],
  ]
  it.each(entries)("%s opens ouro-v2's chat without touching the v1 daemon", async (_name, args, agents, answers) => {
    const bundlesRoot = tempRoot()
    const bundleRoot = writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    const deps = chatDeps(bundlesRoot, agents, answers)

    await runOuroCli(args, deps)

    expect(deps.startV2Chat).toHaveBeenCalledExactlyOnceWith("slugger", bundleRoot)
    expect(deps.startChat).not.toHaveBeenCalled()
    expect(deps.checkSocketAlive).not.toHaveBeenCalled()
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
    expect(deps.setExitCode).not.toHaveBeenCalled()
  })

  it.each([[["slugger"], []], [["other", "slugger"], ["2"]]])("plain `ouro` outside a menu does the same for %j", async (agents, answers) => {
    const bundlesRoot = tempRoot()
    const bundleRoot = writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    const deps = { ...chatDeps(bundlesRoot, agents, answers), isTTY: false }

    await runOuroCli([], deps)

    expect(deps.startV2Chat).toHaveBeenCalledExactlyOnceWith("slugger", bundleRoot)
    expect(deps.checkSocketAlive).not.toHaveBeenCalled()
  })

  it("knows a live ouro-v2 daemon when the files carry no sign, and passes on a failed chat's exit code", async () => {
    const bundlesRoot = tempRoot()
    const bundleRoot = writeBundle(bundlesRoot, "slugger", { agentJson: { version: 2 } })
    writeDescriptor(bundleRoot, descriptor(process.pid))
    const deps = chatDeps(bundlesRoot, ["slugger"])
    deps.startV2Chat.mockResolvedValue(3)

    await runOuroCli(["chat", "slugger"], deps)

    expect(deps.setExitCode).toHaveBeenCalledWith(3)
  })

  it("runs the installed ouro-v2 when nothing stands in for it", async () => {
    const bundlesRoot = tempRoot()
    writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    const { startV2Chat: _standIn, ...deps } = chatDeps(bundlesRoot, ["slugger"])
    vi.stubEnv("PATH", installOuroV2(path.dirname(bundlesRoot), "#!/bin/sh\nexit 3\n"))

    try {
      await runOuroCli(["chat", "slugger"], deps)
    } finally {
      vi.unstubAllEnvs()
    }

    expect(deps.setExitCode).toHaveBeenCalledWith(3)
    expect(deps.startChat).not.toHaveBeenCalled()
  })

  it("says what to do when ouro-v2 is missing", async () => {
    const bundlesRoot = tempRoot()
    const bundleRoot = writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    const deps = { ...chatDeps(bundlesRoot, ["slugger"]), startV2Chat: vi.fn(async () => null) }

    const refusal = await runOuroCli(["chat", "slugger"], deps).catch((error: unknown) => error)

    expect(refusal).toMatchObject({ code: "v2-missing" })
    expect((refusal as Error).message).toMatch(/run: ouro update|install-a-release/)
  })
})

describe("the home menu's other entries for an agent that runs on ouro-v2", () => {
  it("starts the agent from Start Ouro", async () => {
    const bundlesRoot = tempRoot()
    const bundleRoot = writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    writeDescriptor(bundleRoot, descriptor(EXITED_PID))
    const captureV2Command = vi.fn(async () => ({ exitCode: 0, stdout: "daemon slugger up", stderr: "" }))
    const deps = { ...chatDeps(bundlesRoot, ["slugger"], ["2"]), checkSocketAlive: vi.fn(async () => false), captureV2Command }

    expect(await runOuroCli([], deps)).toBe("daemon slugger up\nIf something seems off: ouro doctor")

    expect(captureV2Command.mock.calls).toEqual([[["up", "--bundle", bundleRoot]]])
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
  })

  it("has ouro-v2 repair the agent from Fix setup issues", async () => {
    const bundlesRoot = tempRoot()
    const bundleRoot = writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    const runV2Command = vi.fn(async () => 0)
    const deps = { ...chatDeps(bundlesRoot, ["slugger"], ["4"]), runV2Command, setExitCode: vi.fn() }

    expect(await runOuroCli([], deps)).toBe("slugger is stopped. Start it: ouro up --agent slugger")

    expect(runV2Command.mock.calls).toEqual([["doctor", repairLine(bundleRoot)]])
    expect(deps.promptInput).toHaveBeenCalledOnce()
  })
})

function repairLine(bundleRoot: string): string[] {
  return ["doctor", "--fix", "--probe", "--bundle", bundleRoot]
}

describe("ouro repair for agents on ouro-v2", () => {
  function repairDeps(bundlesRoot: string, exitCodes: Record<string, number | null> = {}) {
    return {
      ...msgDeps(bundlesRoot),
      homeDir: path.dirname(bundlesRoot),
      setExitCode: vi.fn(),
      runV2Command: vi.fn(async (_name: string, args: string[]) => exitCodes[path.basename(args.at(-1)!, ".ouro")] ?? (Object.values(exitCodes).includes(null) ? null : 0)),
    }
  }

  function ran(bundlesRoot: string, name: string, agentJson: object = V2_AGENT_JSON, pid = process.pid): string {
    const bundleRoot = writeBundle(bundlesRoot, name, { agentJson })
    writeDescriptor(bundleRoot, descriptor(pid))
    return bundleRoot
  }

  it("repairs each agent that belongs here, says why it left the others, and exits with the worst answer", async () => {
    const bundlesRoot = tempRoot()
    const ada = ran(bundlesRoot, "ada")
    const bo = ran(bundlesRoot, "bo")
    writeBundle(bundlesRoot, "cy", { agentJson: V2_AGENT_JSON })
    ran(bundlesRoot, "di", { ...V2_AGENT_JSON, enabled: false }, EXITED_PID)
    const deps = repairDeps(bundlesRoot, { ada: 1, bo: 3 })

    expect(await runOuroCli(["repair"], deps)).toBe([
      "cy: hasn't run on this machine. Start it here: ouro up --agent cy",
      "di: disabled",
      "ada:",
      "bo:",
    ].join("\n"))

    expect(deps.runV2Command.mock.calls).toEqual([["doctor", repairLine(ada)], ["doctor", repairLine(bo)]])
    expect(deps.setExitCode.mock.calls).toEqual([[1]])
  })

  it("repairs the one named, even when it is off, and passes on that something is left to do", async () => {
    const bundlesRoot = tempRoot()
    ran(bundlesRoot, "ada")
    const di = ran(bundlesRoot, "di", { ...V2_AGENT_JSON, enabled: false }, EXITED_PID)
    const deps = repairDeps(bundlesRoot, { di: 3 })

    expect(await runOuroCli(["repair", "--agent", "di"], deps)).toBe("")

    expect(deps.runV2Command.mock.calls).toEqual([["doctor", repairLine(di)]])
    expect(deps.setExitCode.mock.calls).toEqual([[3]])
  })

  it("says that an agent is stopped, which ouro-v2 doesn't, and that starting it is left to do", async () => {
    const bundlesRoot = tempRoot()
    ran(bundlesRoot, "ada", V2_AGENT_JSON, EXITED_PID)
    const deps = repairDeps(bundlesRoot)

    expect(await runOuroCli(["repair"], deps)).toBe("ada is stopped. Start it: ouro up --agent ada")

    expect(deps.setExitCode.mock.calls).toEqual([[3]])
  })

  it("still repairs the v1 agents when ouro-v2 isn't installed", async () => {
    const bundlesRoot = tempRoot()
    ran(bundlesRoot, "ada")
    writeBundle(bundlesRoot, "eve", { agentJson: { version: 2, enabled: true, sync: { enabled: true } }, meta: {} })
    const deps = repairDeps(bundlesRoot, { ada: null })

    await expect(runOuroCli(["repair"], deps)).rejects.toMatchObject({ code: "v2-missing" })

    expect(vi.mocked(deps.writeStdout).mock.calls.flat().join("\n")).toMatch(/eve/)
  })

  it("doesn't prompt on a terminal with no input, and keeps a harder v2 failure", async () => {
    const bundlesRoot = tempRoot()
    ran(bundlesRoot, "ada")
    writeBundle(bundlesRoot, "eve", { agentJson: { version: 2, enabled: true, sync: { enabled: true } } })
    const deps = repairDeps(bundlesRoot, { ada: 1 })
    const promptInput = vi.fn(async () => "1")
    const stderr = vi.spyOn(process.stderr, "write").mockImplementation(() => true)
    try {
      const result = await runOuroCli(["repair"], {
        ...deps, isTTY: true, promptInput, canAskPerson: () => false, writeStderr: createDefaultOuroCliDeps().writeStderr,
      })
      expect(promptInput).not.toHaveBeenCalled()
      expect(result).toContain("eve")
      expect(result).not.toMatch(/Choose|Skip for now/)
      expect(stderr).toHaveBeenCalledWith(expect.stringContaining("eve"))
      expect(stderr).toHaveBeenCalledWith(expect.stringContaining("ada"))
      expect(deps.setExitCode.mock.calls).toEqual([[1]])
    } finally {
      stderr.mockRestore()
    }
  })

  it("leaves a v1 agent that can't be read to v1's repair", async () => {
    const bundlesRoot = tempRoot()
    ran(bundlesRoot, "ada")
    writeBundle(bundlesRoot, "eve", { agentJson: "broken", meta: {} })
    const deps = repairDeps(bundlesRoot)

    expect(await runOuroCli(["repair", "--agent", "eve"], deps)).toMatch(/eve/)
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("names the agents here when there is none of that name", async () => {
    const bundlesRoot = tempRoot()
    ran(bundlesRoot, "ada")
    const deps = repairDeps(bundlesRoot)

    await expect(runOuroCli(["repair", "--agent", "zed"], deps)).rejects.toMatchObject({ code: "no-agent" })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("keeps a name given before the command", () => {
    expect(parseOuroCommand(["--agent", "ada", "repair"])).toEqual({ kind: "repair", agent: "ada" })
  })

  it("is what ouro doctor --fix names, which changes nothing itself", async () => {
    for (const [args, run] of [[["doctor", "--fix"], "ouro repair"], [["doctor", "--fix", "--dry-run", "--agent", "ada"], "ouro repair --agent ada"], [["doctor", "--fix", "--agent", "my ada"], "ouro repair --agent 'my ada'"]] as const) {
      expect(() => parseOuroCommand([...args])).toThrow(`ouro doctor only checks, so nothing was changed. To fix what it finds, run: ${run}`)
    }
  })
})

describe("ouro up when every agent on the machine runs on ouro-v2", () => {
  const PAST_THE_GUARD = "ouro up went on to the v1 daemon"
  const V1_AGENT_JSON = { version: 2, enabled: true, sync: { enabled: true } }

  /** `ouro up` as production wires it, with every launchd and update step a stand-in. */
  function upDeps(bundlesRoot: string, v1DaemonAlive = false) {
    return {
      ...msgDeps(bundlesRoot),
      checkSocketAlive: vi.fn(async () => v1DaemonAlive),
      ensureDaemonBootPersistence: vi.fn(),
      ensureUpdaterAgent: vi.fn(() => "installed" as const),
      checkForCliUpdate: vi.fn(async () => ({ available: false, latestVersion: "0.1.0-alpha.1" })),
      setExitCode: vi.fn(),
      homeDir: path.dirname(bundlesRoot),
      captureV2Command: vi.fn(async (args: string[]) => ({ exitCode: 0, stdout: `ouro-v2 ${args.join(" ")}\n`, stderr: "" })),
    }
  }

  beforeEach(() => {
    vi.stubEnv("OURO_UNATTENDED", undefined)
    updateHooks.applyPendingUpdates.mockReset().mockRejectedValue(new Error(PAST_THE_GUARD))
  })
  afterEach(() => {
    vi.unstubAllEnvs()
  })

  it("starts no v1 daemon and writes no launchd job, counting an agent the v1 lists leave out", async () => {
    const bundlesRoot = tempRoot()
    const slugger = writeBundle(bundlesRoot, "slugger", { agentJson: { ...V2_AGENT_JSON, sync: { enabled: true } } })
    writeBundle(bundlesRoot, "plain", { agentJson: { version: 2 }, meta: { engine: "rust-v2" } })
    fs.mkdirSync(path.join(slugger, "state"))
    fs.writeFileSync(path.join(slugger, "state", "ouro.db"), "")
    writeBundle(bundlesRoot, "scaffold", { agentJson: { version: 2 } })
    writeBundle(bundlesRoot, "off", { agentJson: { ...V1_AGENT_JSON, enabled: false } })
    writeBundle(bundlesRoot, "guide", { agentJson: { ...V1_AGENT_JSON, kind: "library" } })
    const deps = upDeps(bundlesRoot)

    const text = await runOuroCli(["up"], deps)

    expect(text).toBe([
      "plain: hasn't run on this machine. Start it here: ouro up --agent plain",
      `ouro-v2 up --bundle ${slugger}`,
      "If something seems off: ouro doctor",
    ].join("\n"))
    expect(deps.writeStdout).toHaveBeenCalledWith(text)
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
    expect(deps.ensureDaemonBootPersistence).not.toHaveBeenCalled()
    expect(deps.setExitCode).not.toHaveBeenCalled()
    expect(deps.checkForCliUpdate).toHaveBeenCalledOnce()
    expect(deps.ensureUpdaterAgent).toHaveBeenCalledOnce()
  })

  it.each([
    ["is disabled", JSON.stringify({ ...V2_AGENT_JSON, enabled: false }), "slugger: disabled"],
    ["has an agent.json that doesn't parse", "<<<<<<< HEAD", "slugger: hasn't run on this machine."],
  ])("counts an ouro-v2 agent that %s", async (_label, agentJson, expected) => {
    const bundlesRoot = tempRoot()
    const slugger = writeBundle(bundlesRoot, "slugger", { meta: { engine: "rust-v2" } })
    fs.writeFileSync(path.join(slugger, "agent.json"), agentJson)
    fs.mkdirSync(path.join(bundlesRoot, "leftover.ouro"))

    expect(await runOuroCli(["up"], upDeps(bundlesRoot))).toContain(expected)

    // One that may be a v1 agent keeps the v1 daemon.
    fs.writeFileSync(path.join(bundlesRoot, "leftover.ouro", "agent.json"), "<<<<<<< HEAD")
    await expect(runOuroCli(["up"], upDeps(bundlesRoot))).rejects.toThrow(PAST_THE_GUARD)
  })

  it("leaves a v1 daemon that is still running alone and says so", async () => {
    const bundlesRoot = tempRoot()
    writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    const deps = upDeps(bundlesRoot, true)

    expect(await runOuroCli(["up"], deps)).toContain("Ouro's v1 daemon is still running here, and no agent on this machine uses it. Stop it: ouro stop --v1")
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
  })

  it("restarts a running v1 daemon for an update pass, which would otherwise roll the release back", async () => {
    const bundlesRoot = tempRoot()
    writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON })
    vi.stubEnv("OURO_UNATTENDED", "1")

    await expect(runOuroCli(["up"], upDeps(bundlesRoot, true))).rejects.toThrow(PAST_THE_GUARD)
    expect(await runOuroCli(["up"], upDeps(bundlesRoot, false))).toBe("Left as they were, because this is an unattended update: slugger.")
  })

  it.each<[string, Record<string, unknown>]>([
    ["v1 and v2 agents", { slugger: V2_AGENT_JSON, butler: V1_AGENT_JSON }],
    ["only v1 agents", { butler: V1_AGENT_JSON }],
    ["no agents", {}],
  ])("goes on as before with %s", async (_label, agents) => {
    const bundlesRoot = tempRoot()
    for (const [agent, agentJson] of Object.entries(agents)) writeBundle(bundlesRoot, agent, { agentJson })

    await expect(runOuroCli(["up"], upDeps(bundlesRoot))).rejects.toThrow(PAST_THE_GUARD)
  })

  it("gives the update pass no v1 daemon to bring back", () => {
    const homeDir = path.dirname(tempRoot())
    const strandedV1Daemon = (): boolean => createDefaultSelfUpdateDeps({ homeDir }).isDaemonReplacementStranded!()
    const plist = path.join(homeDir, "Library", "LaunchAgents", "bot.ouro.daemon.plist")
    const marker = runtimeReplacementMarkerPath(path.join(homeDir, ".ouro-cli"))
    for (const file of [plist, marker]) {
      fs.mkdirSync(path.dirname(file), { recursive: true })
      fs.writeFileSync(file, "")
    }
    fs.utimesSync(marker, new Date(0), new Date(0))
    const platform = vi.spyOn(process, "platform", "get").mockReturnValue("darwin")
    launchctl.mockImplementation(() => { throw new Error("the job isn't loaded") })
    try {
      writeBundle(path.join(homeDir, "AgentBundles"), "butler", { agentJson: V1_AGENT_JSON })
      expect(strandedV1Daemon()).toBe(true)
      writeBundle(path.join(homeDir, "AgentBundles"), "butler", { agentJson: V2_AGENT_JSON })
      expect(strandedV1Daemon()).toBe(false)
    } finally {
      platform.mockRestore()
    }
  })
})

describe("findOuroV2Binary", () => {
  it("takes the first executable file on PATH, then ~/.local/bin", () => {
    const homeDir = path.dirname(tempRoot())
    const local = path.join(homeDir, ".local", "bin")
    fs.mkdirSync(local, { recursive: true })
    fs.writeFileSync(path.join(local, "ouro-v2"), "", { mode: 0o755 })
    const onlyDir = path.join(homeDir, "dir")
    fs.mkdirSync(path.join(onlyDir, "ouro-v2"), { recursive: true })
    expect(findOuroV2Binary({ searchPath: `${onlyDir}${path.delimiter}`, homeDir })).toBe(path.join(local, "ouro-v2"))

    const bin = installOuroV2(homeDir, "")
    expect(findOuroV2Binary({ searchPath: `${onlyDir}${path.delimiter}${bin}`, homeDir })).toBe(path.join(bin, "ouro-v2"))
    expect(findOuroV2Binary({ searchPath: bin, homeDir, platform: "win32" })).toBeNull()
    vi.stubEnv("PATH", undefined)
    expect(findOuroV2Binary({ homeDir })).toBe(path.join(local, "ouro-v2"))
    vi.unstubAllEnvs()
  })
})

describe("startV2Chat", () => {
  it("runs ouro-v2 chat on the bundle and returns how it ended", async () => {
    const homeDir = path.dirname(tempRoot())
    const seen = path.join(homeDir, "args")
    const bundleRoot = path.join(homeDir, "Agent Bundles", "slugger.ouro")
    const listeners = process.listenerCount("SIGINT")
    const searchPath = installOuroV2(homeDir, `#!/bin/sh\nprintf '%s\\n' "$@" > '${seen}'\nexit 3\n`)
    expect(await startV2Chat("slugger", bundleRoot, { searchPath, homeDir })).toBe(3)
    expect(fs.readFileSync(seen, "utf-8")).toBe(`chat\n--bundle\n${bundleRoot}\n`)

    installOuroV2(homeDir, "#!/bin/sh\nkill -TERM $$\n")
    expect(await startV2Chat("slugger", bundleRoot, { searchPath, homeDir })).toBe(143)
    expect(process.listenerCount("SIGINT")).toBe(listeners)
  })

  it("fails when the program can't start", async () => {
    const homeDir = path.dirname(tempRoot())
    const searchPath = installOuroV2(homeDir, "#!/no/such/interpreter\n")
    await expect(startV2Chat("slugger", homeDir, { searchPath, homeDir })).rejects.toThrow("ENOENT")
  })

  it("returns null when ouro-v2 is missing", async () => {
    const homeDir = path.dirname(tempRoot())
    expect(await startV2Chat("slugger", homeDir, { searchPath: "", homeDir })).toBeNull()
  })
})

describe("choosing the agent when none is named", () => {
  const V2_META = { engine: "rust-v2" }

  it("uses the one ouro-v2 agent, which v1's daemon still leaves alone", async () => {
    const bundlesRoot = tempRoot()
    writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON, meta: V2_META })

    const output = await runOuroCli(["friend", "list"], msgDeps(bundlesRoot))

    expect(output).toContain("no friends found")
    expect(listHomeBundleAgents({ bundlesRoot })).toEqual([])
  })

  it("keeps an agent moved to ouro-v2 off v1's list, though its agent.json is still one v1 could run", () => {
    const bundlesRoot = tempRoot()
    const agentJson = { ...V2_AGENT_JSON, providerFallback: undefined, vault: { email: "b@ouro.bot", serverUrl: "https://vault.ouroboros.bot" } }
    writeBundle(bundlesRoot, "ada", { agentJson })
    writeBundle(bundlesRoot, "butler", { agentJson })
    expect(listHomeBundleAgents({ bundlesRoot, machineId: null })).toEqual(["ada", "butler"])
    writeBundle(bundlesRoot, "butler", { agentJson, meta: V2_META })
    expect(listHomeBundleAgents({ bundlesRoot, machineId: null })).toEqual(["ada"])
  })

  it("offers v1's agents and enabled ouro-v2 agents only", () => {
    const bundlesRoot = tempRoot()
    const plain = { ...V2_AGENT_JSON, providerFallback: undefined }
    writeBundle(bundlesRoot, "butler", { agentJson: { ...plain, vault: { email: "b@ouro.bot", serverUrl: "https://vault.ouroboros.bot" } } })
    writeBundle(bundlesRoot, "slugger", { agentJson: V2_AGENT_JSON, meta: V2_META })
    writeBundle(bundlesRoot, "resting", { agentJson: { ...V2_AGENT_JSON, enabled: false }, meta: V2_META })
    writeBundle(bundlesRoot, "guide", { agentJson: { ...V2_AGENT_JSON, kind: "library" }, meta: V2_META })
    writeBundle(bundlesRoot, "bare", { agentJson: plain })
    const { humanFacing: _human, agentFacing: _agent, ...lanes } = V2_AGENT_JSON as Record<string, unknown>
    writeBundle(bundlesRoot, "tryout", { agentJson: { ...lanes, outward: { provider: "synthetic", model: "synthetic" }, inner: { provider: "synthetic", model: "synthetic" } }, meta: V2_META })

    expect(listChoosableAgents({ bundlesRoot })).toEqual(["butler", "slugger"])

    fs.rmSync(path.join(bundlesRoot, "butler.ouro"), { recursive: true })
    fs.rmSync(path.join(bundlesRoot, "slugger.ouro"), { recursive: true })
    expect(listChoosableAgents({ bundlesRoot })).toEqual(["tryout"])
  })

  it.each([
    ["friend list", ["friend", "list"]],
    ["whoami", ["whoami"]],
    ["chat", ["chat"]],
    ["ouro alone", []],
  ])("names the agents and exits 1 without asking when no one can answer: %s", async (_name, args) => {
    const deps = { ...chatDeps(tempRoot(), ["butler", "slugger"]), canAskPerson: () => false }

    const output = await runOuroCli(args, deps)

    expect(output).toContain("butler, slugger")
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
    expect(deps.promptInput).not.toHaveBeenCalled()
    expect(deps.startV2Chat).not.toHaveBeenCalled()
  })

  it.each([
    ["session list", ["session", "list", "--json"]],
    ["whoami", ["whoami"]],
  ])("still answers with exit 0 on a Mac with no agents: %s", async (_name, args) => {
    const deps = { ...chatDeps(tempRoot(), []), canAskPerson: () => false }

    expect(await runOuroCli(args, deps)).toContain("no agents found")
    expect(deps.setExitCode).not.toHaveBeenCalled()
  })
})
