import { EventEmitter } from "node:events"
import * as fs from "node:fs"
import * as net from "node:net"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

import type { RunSenseTurnResult } from "../../senses/shared-turn"

function socketPath(name: string): string {
  return path.join(os.tmpdir(), `${name}-${Date.now()}-${Math.random().toString(16).slice(2)}.sock`)
}

function settledResult(response = "ok"): RunSenseTurnResult {
  return {
    response,
    ponderDeferred: false,
    deliveries: [],
    deliveryFailures: [],
    turnOutcome: "settled",
  }
}

function connect(target: string): Promise<net.Socket> {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection(target)
    socket.once("connect", () => resolve(socket))
    socket.once("error", reject)
  })
}

function collectFrames(socket: net.Socket) {
  const frames: any[] = []
  let buffer = ""
  socket.on("data", (chunk) => {
    buffer += chunk.toString("utf8")
    for (;;) {
      const newline = buffer.indexOf("\n")
      if (newline < 0) break
      const line = buffer.slice(0, newline).trim()
      buffer = buffer.slice(newline + 1)
      if (line) frames.push(JSON.parse(line))
    }
  })
  return frames
}

async function waitForFrame(frames: any[], predicate: (frame: any) => boolean): Promise<any> {
  for (let attempt = 0; attempt < 100; attempt++) {
    const found = frames.find(predicate)
    if (found) return found
    await new Promise((resolve) => setTimeout(resolve, 5))
  }
  throw new Error("frontend frame did not arrive")
}

describe("frontend socket", () => {
  const cleanup: Array<() => Promise<void>> = []

  afterEach(async () => {
    while (cleanup.length > 0) await cleanup.pop()!()
  })

  it("does not prepare or run a turn when its client closes during asynchronous target validation", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const validating = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    const session = { id: "11111111-1111-4111-8111-111111111111", host: "cmux" as const, label: "isolated coding terminal" }
    const runner = vi.fn(async () => settledResult())
    const service = new FrontendSessionService({
      runner,
      shepherdTargets: async () => { validating.resolve(); await release.promise; return [session] },
    })
    const prepare = vi.spyOn(service, "prepareTurn")
    const target = socketPath("composer-validation-close")
    console.info(`Resources: exact-owned closed-validation socket ${target}`)
    const server = await startFrontendSocketServer({ socketPath: target, service })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    socket.write(`${JSON.stringify({ protocolVersion: 1, id: "start", method: "turn.start", params: {
      turnId: "closed-composer-turn", agent: "boss", friendId: "owner", channel: "cli",
      sessionKey: `shepherd:${session.id}`, message: "must not run", shepherdSession: session,
    } })}\n`)
    await validating.promise
    const closed = new Promise<void>(resolve => socket.once("close", resolve))
    socket.destroy()
    await closed
    // Allow the server's remote close cleanup to run before target validation resolves.
    await new Promise(resolve => setTimeout(resolve, 20))
    release.resolve()
    await new Promise(resolve => setTimeout(resolve, 20))
    expect(prepare).not.toHaveBeenCalled()
    expect(runner).not.toHaveBeenCalled()
    expect(service.hasTurn("closed-composer-turn")).toBe(false)
  })

  it("validates daemon target/identity, pins a UUID despite focus changes and fails disappearance", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const { SocketFrontendClient } = await import("../../heart/frontend-socket-client")
    const session = { id: "11111111-1111-4111-8111-111111111111", host: "cmux" as const, label: "Copilot / repo / work / tab" }
    let targets = [session]
    const received: any[] = []
    const service = new FrontendSessionService({
      runner: async input => { received.push(input); return settledResult() },
      shepherdTargets: async (_agent, friendId) => {
        if (friendId !== "owner") throw new Error("existing local-family identity required")
        return targets
      },
    })
    const server = await startFrontendSocketServer({ socketPath: socketPath("composer-routing"), service })
    cleanup.push(() => server.stop())
    const client = new SocketFrontendClient(server.socketPath)
    cleanup.push(async () => client.close())
    await expect(client.request("shepherd.targets", { agent: "boss", friendId: "wrong" })).rejects.toThrow("local-family")
    expect(await client.request("shepherd.targets", { agent: "boss", friendId: "owner" })).toEqual({ targets: [session] })
    await expect(client.request("shepherd.targets", { agent: "boss", friendId: "owner", composerTty: "../invalid" })).rejects.toThrow("terminal device")
    const request = { turnId: "composer-turn", agent: "boss", friendId: "owner", channel: "cli", sessionKey: `shepherd:${session.id}`,
      message: "  exact message  ", composerTty: "/dev/ttys009", shepherdSession: { ...session, label: "client-spoofed label" } }
    await expect(client.request("turn.start", { ...request, sessionKey: "wrong" })).rejects.toThrow("per-surface")
    await expect(client.request("turn.start", request)).resolves.toMatchObject({ accepted: true })
    await new Promise(resolve => setTimeout(resolve, 10))
    expect(received[0]).toMatchObject({ userMessage: "  exact message  ", shepherdSession: session })
    targets = [{ ...session, id: "22222222-2222-4222-8222-222222222222" }]
    await expect(client.request("turn.start", { ...request, turnId: "gone" })).rejects.toThrow("unavailable")
    await expect(client.request("turn.start", { ...request, turnId: "bad", shepherdSession: {} })).rejects.toThrow("UUID")
    expect(await client.request("turn.status", { ...request, turnId: "missing" })).toEqual({ state: "unknown", events: [] })
    expect(received).toHaveLength(1)
  })

  it("reconciles a dropped first acknowledgement over the real Unix socket and durable journal exactly once", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { FrontendJournalStore } = await import("../../heart/frontend-journal")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const { SocketFrontendClient } = await import("../../heart/frontend-socket-client")
    const { ShepherdComposer } = await import("../../senses/shepherd/composer")
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "composer-ack-journal-"))
    console.info(`Resources: exact-owned journal fixture ${root}`)
    const target = { id: "11111111-1111-4111-8111-111111111111", host: "cmux" as const, label: "Copilot / isolated fixture" }
    let turns = 0
    const service = new FrontendSessionService({
      journal: new FrontendJournalStore({ agentRoot: () => root }),
      shepherdTargets: async () => [target],
      runner: async input => {
        turns += 1
        input.frontendEventSink!.onEvent({ type: "text_delta", data: { text: "preliminary" } })
        input.frontendEventSink!.onEvent({ type: "assistant_delivery", data: { text: "journal-authoritative answer" } })
        return settledResult("final fallback")
      },
    })
    const server = await startFrontendSocketServer({ socketPath: socketPath("composer-ack"), service })
    cleanup.push(() => server.stop())
    const transport = new SocketFrontendClient(server.socketPath)
    const composer = new ShepherdComposer({
      agent: "boss", friendId: "owner", target,
      client: {
        async request(method, params) {
          const result = await transport.request(method, params)
          if (method === "turn.start") {
            transport.close()
            throw new Error("first acknowledgement lost")
          }
          return result
        },
        // Simulate a failed acknowledgement connection dropping its event frames too.
        onEvent: () => () => {},
        onClose: () => () => {},
        close: () => transport.close(),
      },
    })
    cleanup.push(async () => composer.close())
    await expect(composer.submit("exact human")).resolves.toBe("journal-authoritative answer")
    expect(turns).toBe(1)
    expect(service.loadSession({ agent: "boss", friendId: "owner", sessionKey: composer.sessionKey }).events.filter(event => event.type === "user_message"))
      .toHaveLength(1)
  })

  it("derives a stable frontend path within the Unix socket limit", async () => {
    const { frontendSocketPathForDaemon } = await import("../../heart/frontend-socket")
    expect(frontendSocketPathForDaemon("/tmp/ouro.sock")).toBe("/tmp/ouro.sock.frontend")

    const longCommandPath = path.join(os.tmpdir(), `${"long-".repeat(30)}daemon.sock`)
    const first = frontendSocketPathForDaemon(longCommandPath)
    const second = frontendSocketPathForDaemon(longCommandPath)
    expect(Buffer.byteLength(first)).toBeLessThanOrEqual(100)
    expect(first).toBe(second)
    expect(frontendSocketPathForDaemon(`${longCommandPath}-other`)).not.toBe(first)
  })

  it("buffers partial frames and accepts multiple newline-delimited requests", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-frames")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner: async () => settledResult() }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"one","method":"session.subscribe","params":{"sessionKey":"sess')
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(frames).toEqual([])
    socket.write('-1"}}\n{"protocolVersion":1,"id":"two","method":"session.unsubscribe","params":{"sessionKey":"sess-1"}}\n')

    await waitForFrame(frames, (frame) => frame.id === "two")
    expect(frames.filter((frame) => frame.id === "one" || frame.id === "two")).toEqual([
      { protocolVersion: 1, id: "one", ok: true, result: { subscribed: true } },
      { protocolVersion: 1, id: "two", ok: true, result: { subscribed: false } },
    ])
    socket.destroy()
  })

  it("starts and cancels an exact turn while publishing its terminal event", async () => {
    const runner = vi.fn(async (input: any) => {
      await new Promise<void>((resolve) => input.signal.addEventListener("abort", () => resolve(), { once: true }))
      return { ...settledResult(""), turnOutcome: "aborted" as const }
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-cancel")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"sub","method":"session.subscribe","params":{"sessionKey":"session-1"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "sub")
    socket.write('{"protocolVersion":1,"id":"start","method":"turn.start","params":{"turnId":"turn-1","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-1","message":"hello"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "start")
    socket.write('{"protocolVersion":1,"id":"cancel","method":"turn.cancel","params":{"turnId":"turn-1"}}\n')

    expect(await waitForFrame(frames, (frame) => frame.id === "cancel")).toMatchObject({
      ok: true,
      result: { cancelled: true },
    })
    expect(await waitForFrame(frames, (frame) => frame.event === "turn.cancelled")).toMatchObject({
      protocolVersion: 1,
      event: "turn.cancelled",
      sessionKey: "session-1",
      sequence: 3,
      turnId: "turn-1",
      result: { outcome: "aborted" },
    })
    socket.destroy()
  })

  it("takes another message for a running turn from any client, and refuses one for a turn that has ended", async () => {
    const heard = Promise.withResolvers<string>()
    const runner = vi.fn(async (input: any) => {
      while (!input.followUps.waiting()) await new Promise((resolve) => setImmediate(resolve))
      heard.resolve(input.followUps.take()[0].text)
      return settledResult("stopped")
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-say")
    const server = await startFrontendSocketServer({ socketPath: target, service: new FrontendSessionService({ runner }) })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)
    socket.write('{"protocolVersion":1,"id":"sub","method":"session.subscribe","params":{"sessionKey":"session-1"}}\n')
    socket.write('{"protocolVersion":1,"id":"start","method":"turn.start","params":{"turnId":"turn-1","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-1","message":"hello"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "start")

    const other = await connect(target)
    const replies = collectFrames(other)
    const say = '"method":"turn.say","params":{"turnId":"turn-1","messageId":"m1","message":"stop"}}\n'
    other.write(`{"protocolVersion":1,"id":"say",${say}`)
    expect(await waitForFrame(replies, (frame) => frame.id === "say")).toMatchObject({ ok: true, result: { accepted: true } })
    expect(await heard.promise).toBe("stop")
    expect(await waitForFrame(frames, (frame) => frame.messageId === "m1")).toMatchObject({ event: "user.message", turnId: "turn-1", text: "stop" })
    expect(await waitForFrame(frames, (frame) => frame.event === "turn.completed")).not.toHaveProperty("unread")
    other.write(`{"protocolVersion":1,"id":"late",${say}`)
    expect(await waitForFrame(replies, (frame) => frame.id === "late")).toMatchObject({ ok: true, result: { accepted: false } })
    socket.destroy()
    other.destroy()
  })

  it("survives an abrupt frontend disconnect while the owned turn unwinds", async () => {
    const release = Promise.withResolvers<void>()
    const runner = vi.fn(async () => {
      await release.promise
      return settledResult()
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const service = new FrontendSessionService({ runner })
    const target = socketPath("frontend-reset")
    const server = await startFrontendSocketServer({ socketPath: target, service })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"start","method":"turn.start.observe-only","params":{"turnId":"turn-reset","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-reset","message":"observe"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "start")
    await vi.waitFor(() => expect(runner).toHaveBeenCalledOnce())
    socket.destroy(new Error("synthetic frontend disconnect"))
    release.resolve()
    await vi.waitFor(() => expect(service.hasTurn("turn-reset")).toBe(false))

    const replacement = await connect(target)
    const replacementFrames = collectFrames(replacement)
    replacement.write('{"protocolVersion":1,"id":"sub","method":"session.subscribe","params":{"sessionKey":"replacement"}}\n')
    expect(await waitForFrame(replacementFrames, (frame) => frame.id === "sub")).toMatchObject({
      ok: true,
      result: { subscribed: true },
    })
    replacement.destroy()
  })

  it("forwards only a validated Workbench runtime MCP into the reserved turn", async () => {
    const executable = path.join(os.tmpdir(), `workbench-mcp-${Date.now()}`)
    fs.writeFileSync(executable, "#!/bin/sh\n", { mode: 0o755 })
    let observedRuntimeMcp: unknown
    const runner = vi.fn(async (input: any) => {
      observedRuntimeMcp = input.runtimeMcpServers
      return settledResult()
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-runtime-mcp")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner }),
    })
    cleanup.push(async () => {
      await server.stop()
      fs.rmSync(executable, { force: true })
    })
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write(`${JSON.stringify({
      protocolVersion: 1,
      id: "start",
      method: "turn.start",
      params: {
        turnId: "turn-1",
        agent: "boss",
        friendId: "friend-1",
        channel: "mcp",
        sessionKey: "session-1",
        message: "hello",
        runtimeMcpServers: {
          ouro_workbench: {
            command: executable,
            args: [],
            env: {
              BUN_BIN: executable,
              CMUX_BUNDLED_CLI_PATH: executable,
              CMUX_SOCKET_PATH: target,
              CMUX_SOCKET_CAPABILITY: "capability-token",
            },
          },
        },
      },
    })}\n`)

    expect(await waitForFrame(frames, (frame) => frame.id === "start")).toMatchObject({
      ok: true,
      result: { accepted: true },
    })
    await vi.waitFor(() => expect(runner).toHaveBeenCalledOnce())
    expect(observedRuntimeMcp).toEqual({
      ouro_workbench: {
        command: executable,
        args: [],
        env: {
          BUN_BIN: executable,
          CMUX_BUNDLED_CLI_PATH: executable,
          CMUX_SOCKET_PATH: target,
          CMUX_SOCKET_CAPABILITY: "capability-token",
        },
      },
    })
    socket.destroy()
  })

  it("rejects invalid runtime MCP input before accepting the turn", async () => {
    const runner = vi.fn(async () => settledResult())
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frmcpbad")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"start","method":"turn.start","params":{"turnId":"turn-1","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-1","message":"hello","runtimeMcpServers":{"other":{"command":"/bin/echo"}}}}\n')

    expect(await waitForFrame(frames, (frame) => frame.id === "start")).toEqual({
      protocolVersion: 1,
      id: "start",
      ok: false,
      error: {
        code: "turn_rejected",
        message: "runtimeMcpServers supports only ouro_workbench",
      },
    })
    expect(runner).not.toHaveBeenCalled()
    socket.destroy()
  })

  it("labels a non-Error preparation failure as definitively unstarted", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const runner = vi.fn(async () => settledResult())
    const service = new FrontendSessionService({ runner })
    vi.spyOn(service, "prepareTurn").mockImplementationOnce(() => { throw "owned preparation refusal" })
    const server = await startFrontendSocketServer({ socketPath: socketPath("unstarted-string"), service })
    cleanup.push(() => server.stop())
    const socket = await connect(server.socketPath)
    const frames = collectFrames(socket)
    socket.write(`${JSON.stringify({ protocolVersion: 1, id: "refused", method: "turn.start", params: {
      turnId: "unstarted", agent: "boss", friendId: "owner", channel: "cli", sessionKey: "session", message: "must not run",
    } })}\n`)
    expect(await waitForFrame(frames, frame => frame.id === "refused")).toMatchObject({
      ok: false, error: { code: "turn_rejected", message: "owned preparation refusal" },
    })
    expect(runner).not.toHaveBeenCalled()
    expect(service.hasTurn("unstarted")).toBe(false)
    socket.destroy()
  })

  it("forwards tool-free mode and rejects tool-bearing observe-only turns", async () => {
    const runner = vi.fn(async (input: any) => {
      expect(input.disableTools).toBe(true)
      expect(input.disablePersistence).toBe(true)
      return settledResult()
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("tool-free")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"safe","method":"turn.start.observe-only","params":{"turnId":"turn-safe","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-safe","message":"observe"}}\n')
    expect(await waitForFrame(frames, (frame) => frame.id === "safe")).toMatchObject({
      ok: true,
      result: { accepted: true },
    })
    await vi.waitFor(() => expect(runner).toHaveBeenCalledOnce())

    socket.write('{"protocolVersion":1,"id":"unsafe","method":"turn.start.observe-only","params":{"turnId":"turn-unsafe","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-unsafe","message":"observe","runtimeMcpServers":{"ouro_workbench":{"command":"/bin/echo","args":[]}}}}\n')
    expect(await waitForFrame(frames, (frame) => frame.id === "unsafe")).toMatchObject({
      ok: false,
      error: { code: "turn_rejected", message: "turn.start.observe-only cannot include runtimeMcpServers" },
    })
    socket.write('{"protocolVersion":1,"id":"legacy-field","method":"turn.start","params":{"turnId":"turn-legacy","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-legacy","message":"observe","toolMode":"none"}}\n')
    expect(await waitForFrame(frames, (frame) => frame.id === "legacy-field")).toMatchObject({
      ok: false,
      error: { code: "turn_rejected", message: "toolMode is unsupported; use turn.start.observe-only" },
    })
    socket.destroy()
  })

  it("releases ephemeral session sequence state after the terminal event", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("ephemeral-sequence")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner: async () => settledResult() }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"sub","method":"session.subscribe","params":{"sessionKey":"session-ephemeral"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "sub")
    socket.write('{"protocolVersion":1,"id":"start","method":"turn.start.observe-only","params":{"turnId":"turn-ephemeral","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-ephemeral","message":"observe"}}\n')
    await waitForFrame(frames, (frame) => frame.event === "turn.completed")

    socket.write('{"protocolVersion":1,"id":"resub","method":"session.subscribe","params":{"sessionKey":"session-ephemeral"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "resub")
    server.publish("session-ephemeral", "snapshot")
    expect(await waitForFrame(frames, (frame) => frame.event === "snapshot")).toMatchObject({
      sessionKey: "session-ephemeral",
      sequence: 1,
    })
    socket.destroy()
  })

  it("validates every Workbench runtime MCP field", async () => {
    const runner = vi.fn(async () => settledResult())
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frmcpfields")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)
    const base = {
      agent: "boss",
      friendId: "friend-1",
      channel: "mcp",
      message: "hello",
    }
    const validEnv = {
      BUN_BIN: "/bin/echo",
      CMUX_BUNDLED_CLI_PATH: "/bin/echo",
      CMUX_SOCKET_PATH: target,
      CMUX_SOCKET_CAPABILITY: "capability-token",
    }
    const cases = [
      ["empty", {}, null],
      ["args-omitted", { ouro_workbench: { command: "/bin/echo" } }, "env requires exactly"],
      ["extra", { ouro_workbench: { command: "/bin/echo", cwd: "/tmp" } }, "supports only command, args, and env"],
      ["relative", { ouro_workbench: { command: "echo" } }, "command must be absolute"],
      ["directory", { ouro_workbench: { command: os.tmpdir() } }, "command must be executable"],
      ["missing", { ouro_workbench: { command: "/tmp/does-not-exist" } }, "command must be executable"],
      ["args-object", { ouro_workbench: { command: "/bin/echo", args: {} } }, "args must be an empty string array"],
      ["args-non-string", { ouro_workbench: { command: "/bin/echo", args: [1] } }, "args must be an empty string array"],
      ["args-non-empty", { ouro_workbench: { command: "/bin/echo", args: ["x"] } }, "args must be an empty string array"],
      ["env-extra", { ouro_workbench: { command: "/bin/echo", env: { ...validEnv, EXTRA: "x" } } }, "env requires exactly"],
      ["env-bun-relative", { ouro_workbench: { command: "/bin/echo", env: { ...validEnv, BUN_BIN: "bun" } } }, "BUN_BIN must be absolute"],
      ["env-socket-relative", { ouro_workbench: { command: "/bin/echo", env: { ...validEnv, CMUX_SOCKET_PATH: "workbench.sock" } } }, "CMUX_SOCKET_PATH must be absolute"],
      ["env-socket-file", { ouro_workbench: { command: "/bin/echo", env: { ...validEnv, CMUX_SOCKET_PATH: "/bin/echo" } } }, "must be a live Unix socket"],
      ["env-capability", { ouro_workbench: { command: "/bin/echo", env: { ...validEnv, CMUX_SOCKET_CAPABILITY: "not valid" } } }, "CMUX_SOCKET_CAPABILITY is invalid"],
    ] as const

    for (const [id, runtimeMcpServers, error] of cases) {
      socket.write(`${JSON.stringify({
        protocolVersion: 1,
        id,
        method: "turn.start",
        params: {
          ...base,
          turnId: `turn-${id}`,
          sessionKey: `session-${id}`,
          runtimeMcpServers,
        },
      })}\n`)
      const frame = await waitForFrame(frames, (candidate) => candidate.id === id)
      if (error) {
        expect(frame).toMatchObject({ ok: false, error: { code: "turn_rejected", message: expect.stringContaining(error) } })
      } else {
        expect(frame).toMatchObject({ ok: true, result: { accepted: true } })
      }
    }
    await vi.waitFor(() => expect(runner).toHaveBeenCalledOnce())
    socket.destroy()
  })

  it("rejects a conflicting session start before acknowledging it", async () => {
    const entered = Promise.withResolvers<AbortSignal>()
    const runner = vi.fn(async (input: any) => {
      entered.resolve(input.signal)
      await new Promise<void>((resolve) => input.signal.addEventListener("abort", () => resolve(), { once: true }))
      return { ...settledResult(""), turnOutcome: "aborted" as const }
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("fconflict")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner }),
    })
    cleanup.push(() => server.stop())
    const first = await connect(target)
    const second = await connect(target)
    const firstFrames = collectFrames(first)
    const secondFrames = collectFrames(second)
    const params = {
      agent: "boss",
      friendId: "friend-1",
      channel: "mcp",
      sessionKey: "session-1",
      message: "hello",
    }

    first.write(`${JSON.stringify({ protocolVersion: 1, id: "first", method: "turn.start", params: { ...params, turnId: "turn-1" } })}\n`)
    await waitForFrame(firstFrames, (frame) => frame.id === "first")
    await entered.promise
    second.write(`${JSON.stringify({ protocolVersion: 1, id: "second", method: "turn.start", params: { ...params, turnId: "turn-2" } })}\n`)

    expect(await waitForFrame(secondFrames, (frame) => frame.id === "second")).toEqual({
      protocolVersion: 1,
      id: "second",
      ok: false,
      error: {
        code: "turn_rejected",
        message: "frontend session already has an active turn: session-1",
      },
    })
    expect(firstFrames.some((frame) => frame.event === "turn.failed")).toBe(false)
    first.destroy()
    second.destroy()
  })

  it("cancels only turns owned by a disconnected client", async () => {
    const entered = Promise.withResolvers<AbortSignal>()
    const runner = vi.fn(async (input: any) => {
      entered.resolve(input.signal)
      await new Promise<void>((resolve) => input.signal.addEventListener("abort", () => resolve(), { once: true }))
      return { ...settledResult(""), turnOutcome: "aborted" as const }
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-disconnect")
    const service = new FrontendSessionService({ runner })
    const server = await startFrontendSocketServer({ socketPath: target, service })
    cleanup.push(() => server.stop())
    const owner = await connect(target)
    const observer = await connect(target)
    const frames = collectFrames(owner)

    owner.write('{"protocolVersion":1,"id":"start","method":"turn.start","params":{"turnId":"turn-owned","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-1","message":"hello"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "start")
    const signal = await entered.promise
    observer.destroy()
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(signal.aborted).toBe(false)

    owner.destroy()
    await vi.waitFor(() => expect(signal.aborted).toBe(true))
  })

  it("returns typed errors for malformed and unsupported requests", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-errors")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner: async () => settledResult() }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('not-json\n')
    socket.write('[]\n')
    socket.write('{"protocolVersion":2,"id":"version","method":"session.subscribe","params":{"sessionKey":"session-1"}}\n')
    socket.write('{"protocolVersion":1,"id":"unknown","method":"nope","params":{}}\n')
    socket.write('{"protocolVersion":1,"id":"invalid","method":"turn.start","params":{"turnId":""}}\n')
    socket.write('{"protocolVersion":1,"id":7,"method":"session.subscribe"}\n')

    await waitForFrame(frames, (frame) => frame.error?.message === "sessionKey must be a non-empty string")
    expect(frames).toEqual([
      { protocolVersion: 1, id: null, ok: false, error: { code: "parse_error", message: "invalid JSON frame" } },
      { protocolVersion: 1, id: null, ok: false, error: { code: "invalid_params", message: "params must be an object" } },
      { protocolVersion: 1, id: "version", ok: false, error: { code: "unsupported_version", message: "protocolVersion must be 1" } },
      { protocolVersion: 1, id: "unknown", ok: false, error: { code: "method_not_found", message: "unknown frontend method: nope" } },
      { protocolVersion: 1, id: "invalid", ok: false, error: { code: "turn_rejected", message: "turnId must be a non-empty string" } },
      { protocolVersion: 1, id: null, ok: false, error: { code: "invalid_params", message: "sessionKey must be a non-empty string" } },
    ])
    socket.destroy()
  })

  it("routes permission decisions through the frontend service", async () => {
    const resolvePermission = vi.fn(() => true)
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-permission")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: {
        subscribe: () => () => undefined,
        resolvePermission,
      } as any,
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"permission","method":"permission.resolve","params":{"requestId":"approval-1","optionId":"allow-once"}}\n')

    expect(await waitForFrame(frames, (frame) => frame.id === "permission")).toEqual({
      protocolVersion: 1,
      id: "permission",
      ok: true,
      result: { resolved: true },
    })
    expect(resolvePermission).toHaveBeenCalledWith("approval-1", "allow-once")
    socket.destroy()
  })

  it("publishes ordered events only to subscribed sessions", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-publish")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner: async () => settledResult() }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"sub","method":"session.subscribe","params":{"sessionKey":"session-1"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "sub")
    server.publish("other-session", "ignored")
    server.publish("session-1", "snapshot")
    server.publish("session-1", "snapshot", { value: 2 })

    await waitForFrame(frames, (frame) => frame.sequence === 2)
    expect(frames.filter((frame) => frame.event)).toEqual([
      { protocolVersion: 1, event: "snapshot", sessionKey: "session-1", sequence: 1 },
      { protocolVersion: 1, event: "snapshot", sessionKey: "session-1", sequence: 2, value: 2 },
    ])
    socket.destroy()
  })

  it("loads journal history through the framed protocol", async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "frontend-socket-load-"))
    const { FrontendJournalStore } = await import("../../heart/frontend-journal")
    const journal = new FrontendJournalStore({ agentRoot: (agent) => path.join(root, `${agent}.ouro`) })
    journal.append({ agent: "boss", friendId: "friend-1", sessionId: "session-1" }, {
      turnId: "turn-1",
      type: "turn_started",
      data: {},
    })
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-load")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner: async () => settledResult(), journal }),
    })
    cleanup.push(async () => {
      await server.stop()
      fs.rmSync(root, { recursive: true, force: true })
    })
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"load","method":"session.load","params":{"agent":"boss","friendId":"friend-1","sessionKey":"session-1","afterSequence":0,"limit":10}}\n')

    expect(await waitForFrame(frames, (frame) => frame.id === "load")).toMatchObject({
      protocolVersion: 1,
      ok: true,
      result: {
        events: [expect.objectContaining({ type: "turn_started", sequence: 1 })],
        lastSequence: 1,
        hasMore: false,
        degraded: false,
      },
    })
    socket.write('{"protocolVersion":1,"id":"load-defaults","method":"session.load","params":{"agent":"boss","friendId":"friend-1","sessionKey":"session-1"}}\n')
    expect(await waitForFrame(frames, (frame) => frame.id === "load-defaults")).toMatchObject({
      ok: true,
      result: { lastSequence: 1 },
    })
    socket.destroy()
  })

  it("publishes failed turns and reports unknown cancellation", async () => {
    const runner = vi.fn()
      .mockRejectedValueOnce(new Error("provider down"))
      .mockRejectedValueOnce("transport gone")
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-failure")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner }),
    })
    cleanup.push(() => server.stop())
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"sub","method":"session.subscribe","params":{"sessionKey":"session-1"}}\n')
    await waitForFrame(frames, (frame) => frame.id === "sub")
    socket.write('{"protocolVersion":1,"id":"cancel","method":"turn.cancel","params":{"turnId":"missing"}}\n')
    socket.write('{"protocolVersion":1,"id":"one","method":"turn.start","params":{"turnId":"turn-1","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-1","message":"hello"}}\n')
    socket.write('{"protocolVersion":1,"id":"two","method":"turn.start","params":{"turnId":"turn-2","agent":"boss","friendId":"friend-1","channel":"mcp","sessionKey":"session-1","message":"hello"}}\n')

    expect(await waitForFrame(frames, (frame) => frame.id === "cancel")).toMatchObject({ result: { cancelled: false } })
    await waitForFrame(frames, (frame) => frame.event === "turn.failed" && frame.turnId === "turn-2")
    expect(frames.filter((frame) => frame.event === "turn.failed")).toEqual([
      { protocolVersion: 1, event: "turn.failed", sessionKey: "session-1", sequence: 3, turnId: "turn-1", journalSequence: null, error: "provider down" },
      { protocolVersion: 1, event: "turn.failed", sessionKey: "session-1", sequence: 6, turnId: "turn-2", journalSequence: null, error: "transport gone" },
    ])
    socket.destroy()
  })

  it("replaces an overflowing event queue with replay-required and closes after drain", async () => {
    class FakeSocket extends EventEmitter {
      writes: string[] = []
      ended = false

      write(chunk: string): boolean {
        this.writes.push(chunk)
        return this.writes.length !== 1
      }

      end(): void {
        this.ended = true
      }
    }

    const { FrontendFrameWriter } = await import("../../heart/frontend-socket")
    const socket = new FakeSocket()
    const replayRequired = vi.fn()
    const writer = new FrontendFrameWriter(socket as any, 1, replayRequired)
    writer.send({ protocolVersion: 1, event: "one", sessionKey: "session-1", sequence: 1 })
    writer.send({ protocolVersion: 1, event: "two", sessionKey: "session-1", sequence: 2 })
    writer.send({ protocolVersion: 1, event: "three", sessionKey: "session-1", sequence: 3 })
    writer.send({ protocolVersion: 1, event: "four", sessionKey: "session-1", sequence: 4 })
    socket.emit("drain")

    expect(socket.writes.map((line) => JSON.parse(line))).toEqual([
      { protocolVersion: 1, event: "one", sessionKey: "session-1", sequence: 1 },
      { protocolVersion: 1, event: "replay_required", lastSequence: 1 },
    ])
    expect(writer.replayRequired).toBe(true)
    expect(replayRequired).toHaveBeenCalledOnce()
    expect(socket.ended).toBe(true)
  })

  it("flushes queued frames across repeated backpressure", async () => {
    class FakeSocket extends EventEmitter {
      writes: string[] = []
      outcomes = [false, false, true]

      write(chunk: string): boolean {
        this.writes.push(chunk)
        return this.outcomes.shift() ?? true
      }

      end(): void {}
    }

    const { FrontendFrameWriter } = await import("../../heart/frontend-socket")
    const socket = new FakeSocket()
    const replayRequired = vi.fn()
    const writer = new FrontendFrameWriter(socket as any, 2, replayRequired)
    writer.send({ protocolVersion: 1, event: "one", sessionKey: "session-1", sequence: 1 })
    writer.send({ protocolVersion: 1, event: "two", sessionKey: "session-1", sequence: 2 })
    socket.emit("drain")
    writer.send({ protocolVersion: 1, event: "three", sessionKey: "session-1", sequence: 3 })
    socket.emit("drain")

    expect(socket.writes.map((line) => JSON.parse(line).event)).toEqual(["one", "two", "three"])
    expect(writer.replayRequired).toBe(false)
    expect(replayRequired).not.toHaveBeenCalled()
  })

  it("rejects an invalid queue bound and a pre-existing non-socket path", async () => {
    const { FrontendFrameWriter, startFrontendSocketServer } = await import("../../heart/frontend-socket")
    expect(() => new FrontendFrameWriter(new EventEmitter() as any, 0, () => undefined)).toThrow("positive integer")

    const target = socketPath("frontend-not-socket")
    fs.writeFileSync(target, "not a socket")
    cleanup.push(async () => { fs.rmSync(target, { force: true }) })
    await expect(startFrontendSocketServer({
      socketPath: target,
      service: {} as any,
    })).rejects.toThrow("not a socket")
  })

  it("replaces a stale Unix socket and translates a hostile dependency throw", async () => {
    const target = socketPath("frontend-stale-socket")
    const stale = net.createServer()
    await new Promise<void>((resolve, reject) => {
      stale.once("error", reject)
      stale.listen(target, resolve)
    })
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: {
        subscribe: () => () => undefined,
        cancelTurn: () => { throw "hostile failure" },
      } as any,
    })
    cleanup.push(async () => {
      await server.stop()
      await new Promise<void>((resolve) => stale.close(() => resolve()))
    })
    const socket = await connect(target)
    const frames = collectFrames(socket)

    socket.write('{"protocolVersion":1,"id":"cancel","method":"turn.cancel","params":{"turnId":"turn-1"}}\n')

    expect(await waitForFrame(frames, (frame) => frame.id === "cancel")).toEqual({
      protocolVersion: 1,
      id: "cancel",
      ok: false,
      error: { code: "invalid_params", message: "hostile failure" },
    })
    socket.destroy()
  })

  it("removes its Unix socket on stop", async () => {
    const { FrontendSessionService } = await import("../../heart/frontend-session-service")
    const { startFrontendSocketServer } = await import("../../heart/frontend-socket")
    const target = socketPath("frontend-stop")
    const server = await startFrontendSocketServer({
      socketPath: target,
      service: new FrontendSessionService({ runner: async () => settledResult() }),
    })

    expect(fs.existsSync(target)).toBe(true)
    await server.stop()
    expect(fs.existsSync(target)).toBe(false)
    await expect(server.stop()).resolves.toBeUndefined()
  })
})
