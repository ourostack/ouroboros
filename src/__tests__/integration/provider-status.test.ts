import { afterEach, describe, expect, it, vi } from "vitest"
import { SocketFrontendClient } from "../../heart/frontend-socket-client"
import { frontendSocketPathForDaemon } from "../../heart/frontend-socket"
import { createHermeticRuntimeHarness, type HermeticRuntimeHarness } from "./fixtures/hermetic-runtime"

describe("built daemon provider status after startup", () => {
  let harness: HermeticRuntimeHarness | null = null
  let client: SocketFrontendClient | null = null
  afterEach(async () => {
    client?.close()
    client = null
    await harness?.cleanup()
    harness = null
  })

  it.each([undefined, "available", "missing"] as const)("tracks actual provider outcomes with backup=%s", async (backupMode) => {
    const backup = backupMode === "available"
    harness = await createHermeticRuntimeHarness({
      backup: backupMode,
      reply: () => ({ calls: [{ name: "settle", args: { answer: "Synthetic answer.", intent: "complete" } }] }),
    })
    expect((await harness.runCli(["up", "--no-repair"])).exitCode).toBe(0)
    client = new SocketFrontendClient(frontendSocketPathForDaemon(harness.socketPath))
    const events: Array<Record<string, unknown>> = []
    client.onEvent((frame) => events.push(frame))
    const who = { agent: harness.agentName, friendId: "owner", sessionKey: "provider-proof" }
    await client.request("session.subscribe", who)
    let turns = 0
    const turn = async (terminal: "turn.completed" | "turn.failed" = "turn.completed") => {
      events.length = 0
      await client!.request("turn.start", { ...who, turnId: `provider-proof-${++turns}`, channel: "cli", message: "Say hello." })
      const terminalEvent = () => events.find((event) => event.event === "turn.completed" || event.event === "turn.failed")
      await vi.waitFor(() => expect(terminalEvent()).toBeDefined(), { timeout: 30_000 })
      expect(terminalEvent()?.event).toBe(terminal)
    }
    const status = async (label: string) => {
      const text = await harness!.runCli(["status", "--agent", who.agent])
      const json = await harness!.runCli(["status", "--json"])
      expect(text.exitCode).toBe(0)
      expect(json.exitCode).toBe(0)
      process.stdout.write(`\n${label} (backup=${backupMode ?? "none"})\n${text.stdout}\n`)
      const providers = JSON.parse(json.stdout).providers as Array<{ lane: string; readiness: string; detail?: string }>
      expect(providers).toHaveLength(2)
      expect(JSON.stringify(providers)).not.toContain("integration-token")
      expect(JSON.stringify(providers)).not.toContain("synthetic-backup-key")
      return { text: text.stdout, providers }
    }
    await turn()
    expect((await status("healthy startup and turn")).providers.every((row) => row.readiness === "ready")).toBe(true)

    harness.setProviderMode("fail-live-check")
    await turn(backup ? "turn.completed" : "turn.failed")
    const failed = await status("primary failed after healthy startup")
    expect(failed.providers.find((row) => row.lane === "outward")).toMatchObject({
      readiness: "failed",
      detail: backup ? expect.stringContaining("answering on the backup anthropic / synthetic-backup") : expect.stringContaining("401"),
    })
    expect(failed.providers.find((row) => row.lane === "outward")?.detail).toContain("401")
    expect(failed.providers.find((row) => row.lane === "inner")?.readiness).toBe("ready")
    if (backup) expect(failed.text).toContain("answering on the backup")
    else expect(failed.text).not.toContain("answering on the backup")

    for (const lane of ["outward", "inner"]) {
      expect((await harness.runCli(["check", "--agent", who.agent, "--lane", lane])).exitCode).toBe(1)
    }
    const checked = await status("both explicit lane checks")
    expect(checked.providers.every((row) => row.readiness === "failed")).toBe(true)
    expect(checked.providers.every((row) => row.detail?.includes("answering on the backup") === backup)).toBe(true)

    if (backup) {
      harness.setBackupMode("fail-live-check")
      await turn("turn.failed")
      const unavailable = await status("backup failed during a real turn")
      expect(unavailable.providers.find((row) => row.lane === "outward")?.detail).not.toContain("answering on the backup")
      for (const lane of ["outward", "inner"]) {
        expect((await harness.runCli(["check", "--agent", who.agent, "--lane", lane])).exitCode).toBe(1)
      }
      expect((await status("both backups unavailable after check")).text).not.toContain("answering on the backup")
    }
    harness.setProviderMode("ok")
    // The stand-in's Retry-After is one second; wait beyond it so the next real turn probes the main.
    await new Promise((resolve) => setTimeout(resolve, 1100))
    await turn()
    const recovered = await status("primary answered again")
    expect(recovered.providers.find((row) => row.lane === "outward")).toMatchObject({ readiness: "ready" })
    expect(recovered.providers.find((row) => row.lane === "outward")?.detail).toBeUndefined()
    expect(recovered.providers.find((row) => row.lane === "inner")?.readiness).toBe("failed")
    expect((await harness.runCli(["check", "--agent", who.agent, "--lane", "inner"])).exitCode).toBe(0)
    expect((await status("both lanes recovered")).providers.every((row) => row.readiness === "ready")).toBe(true)
  })
})
