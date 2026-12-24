import * as fs from "node:fs"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { SocketFrontendClient } from "../../heart/frontend-socket-client"
import { frontendSocketPathForDaemon } from "../../heart/frontend-socket"
import { createHermeticRuntimeHarness, type HermeticRuntimeHarness } from "./fixtures/hermetic-runtime"

describe("saying more to an agent while it works", () => {
  let harness: HermeticRuntimeHarness | null = null
  afterEach(async () => { await harness?.cleanup(); harness = null })

  it("stops a long job before its next action when the person says stop", async () => {
    harness = await createHermeticRuntimeHarness({
      reply: (messages) => {
        if (messages.some((message) => message.role === "user" && JSON.stringify(message.content).includes("STOP-NOW"))) return { calls: [{ name: "settle", args: { answer: "Stopped after the first.", intent: "complete" } }] }
        return { calls: [1, 2, 3].map((n) => ({ name: "shell", args: { command: `touch ${harness!.homeDir}/did-${n}; sleep 2` } })) }
      },
    })
    const did = () => [1, 2, 3].filter((n) => fs.existsSync(path.join(harness!.homeDir, `did-${n}`)))
    expect((await harness.runCli(["up", "--no-repair"])).exitCode).toBe(0)
    const client = new SocketFrontendClient(frontendSocketPathForDaemon(harness.socketPath))
    const events: Array<Record<string, any>> = []
    client.onEvent((frame) => events.push(frame))
    const who = { agent: harness.agentName, friendId: "owner", sessionKey: "talk" }
    await client.request("session.subscribe", who)
    await client.request("turn.start", { ...who, turnId: "job", channel: "cli", message: "do all three" })
    await vi.waitFor(() => expect(did()).toEqual([1]), { timeout: 30_000, interval: 50 })
    expect(await client.request("turn.say", { turnId: "job", messageId: "m1", message: "STOP-NOW" })).toEqual({ accepted: true })
    await vi.waitFor(() => expect(events.some((event) => event.event === "turn.completed")).toBe(true), { timeout: 30_000 })

    expect(did()).toEqual([1])
    expect(events.find((event) => event.messageId === "m1")).toMatchObject({ event: "user.message", turnId: "job", text: "STOP-NOW" })
    expect(events.find((event) => event.event === "turn.completed")).toMatchObject({ result: { response: "Stopped after the first." } })
    expect(await client.request("turn.say", { turnId: "job", messageId: "m2", message: "thanks" })).toEqual({ accepted: false })
    client.close()
  }, 120_000)
})
