import { afterEach, beforeEach, expect, it, vi } from "vitest"

const boot = vi.hoisted(() => ({
  wait: vi.fn(), read: vi.fn(), refresh: vi.fn(), machine: vi.fn(), settled: vi.fn(), start: vi.fn(), log: vi.fn(), configure: vi.fn(), end: vi.fn(),
}))
vi.mock("../../heart/runtime-credentials", () => ({
  waitForRuntimeCredentialBootstrap: boot.wait, readRuntimeCredentialConfig: boot.read,
  refreshRuntimeCredentialConfig: boot.refresh, refreshMachineRuntimeCredentialConfig: boot.machine,
  runtimeCredentialConfigSettled: boot.settled,
}))
vi.mock("../../heart/machine-identity", () => ({ loadOrCreateMachineIdentity: () => ({ machineId: "fixture" }) }))
vi.mock("../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: boot.configure }))
vi.mock("../../nerves/runtime", () => ({ emitNervesEvent: boot.log }))
vi.mock("../../senses/telegram", () => ({ startTelegramSenseApp: boot.start }))
vi.mock("../../repertoire/running-commands", () => ({ endCommands: boot.end }))
const argv = process.argv
beforeEach(() => {
  vi.resetModules()
  vi.clearAllMocks()
  process.argv = ["node", "telegram-entry.js", "--agent", "sanctuary"]
  boot.wait.mockResolvedValue(true)
  boot.read.mockReturnValue({ ok: true })
  boot.refresh.mockResolvedValue(undefined)
  boot.machine.mockResolvedValue(undefined)
  boot.settled.mockReturnValue(false)
})
afterEach(() => { process.argv = argv; vi.restoreAllMocks() })

it("requires an explicit agent before any startup work", async () => {
  process.argv = ["node", "telegram-entry.js"]
  vi.spyOn(console, "error").mockImplementation(() => undefined)
  const exit = vi.spyOn(process, "exit").mockImplementation(() => { throw new Error("process exited") })
  await expect(import("../../senses/telegram-entry")).rejects.toThrow("process exited")
  expect(exit).toHaveBeenCalledWith(1)
  expect(boot.start).not.toHaveBeenCalled()
})

it.each([[true, true], [false, true], [false, false]])("passes managed dependency waiting after bootstrap %s/cache %s and closes once", async (bootstrapped, cached) => {
  boot.wait.mockResolvedValue(bootstrapped)
  boot.read.mockReturnValue({ ok: cached })
  const app = { run: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) }
  boot.start.mockResolvedValue(app)
  const listeners = new Map<string, () => void>()
  vi.spyOn(process, "once").mockImplementation(((event: string, listener: () => void) => { listeners.set(event, listener); return process }) as typeof process.once)
  await import("../../senses/telegram-entry")
  await vi.waitFor(() => expect(app.run).toHaveBeenCalledOnce())
  expect(boot.start).toHaveBeenCalledWith("sanctuary", true)
  expect(boot.refresh).toHaveBeenCalledTimes(!bootstrapped && !cached ? 1 : 0)
  expect(boot.machine).toHaveBeenCalledWith("sanctuary", "fixture", { preserveCachedOnFailure: true })
  listeners.get("SIGTERM")!()
  listeners.get("SIGINT")!()
  await vi.waitFor(() => expect(app.stop).toHaveBeenCalledOnce())
  expect(boot.end.mock.invocationCallOrder[0]).toBeLessThan(app.stop.mock.invocationCallOrder[0])
})

it("skips the machine-config vault read when the daemon's bootstrap already settled it", async () => {
  boot.settled.mockImplementation((_agent: string, kind: string) => kind === "machineRuntimeConfig")
  const app = { run: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) }
  boot.start.mockResolvedValue(app)
  vi.spyOn(process, "once").mockImplementation((() => process) as typeof process.once)
  await import("../../senses/telegram-entry")
  await vi.waitFor(() => expect(app.run).toHaveBeenCalledOnce())
  expect(boot.settled).toHaveBeenCalledWith("sanctuary", "machineRuntimeConfig")
  expect(boot.machine).not.toHaveBeenCalled()
})

it.each([new Error("failed startup"), "primitive failure"])("reports real startup failures without swallowing them", async (error) => {
  boot.machine.mockRejectedValue(new Error("machine refresh unavailable"))
  boot.start.mockRejectedValue(error)
  vi.spyOn(console, "error").mockImplementation(() => undefined)
  const exit = vi.spyOn(process, "exit").mockReturnValue(undefined as never)
  await import("../../senses/telegram-entry")
  await vi.waitFor(() => expect(exit).toHaveBeenCalledWith(1))
  expect(boot.log).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.entry_error" }))
})

it("tells the daemon why it failed, and exits only once that is sent", async () => {
  boot.start.mockRejectedValue(new Error("no owner on record"))
  vi.spyOn(console, "error").mockImplementation(() => undefined)
  const exit = vi.spyOn(process, "exit").mockReturnValue(undefined as never)
  const { send, connected } = process
  const sent = vi.fn()
  try {
    Object.assign(process, { send: sent, connected: true })
    await import("../../senses/telegram-entry")
    await vi.waitFor(() => expect(sent).toHaveBeenCalledWith({ type: "ouro.exitReason", reason: "no owner on record" }, undefined, undefined, expect.any(Function)))
    expect(exit).not.toHaveBeenCalled()
    sent.mock.calls[0]![3]()
    expect(exit).toHaveBeenCalledWith(1)
  } finally {
    Object.assign(process, { send, connected })
  }
})

it("says why when an error ends it after it started", async () => {
  boot.start.mockResolvedValue({ run: vi.fn(async () => undefined), stop: vi.fn(async () => undefined) })
  const listeners = new Map<string, (error?: unknown) => void>()
  vi.spyOn(process, "once").mockImplementation(((event: string, listener: () => void) => { listeners.set(event, listener); return process }) as typeof process.once)
  const said = vi.spyOn(console, "error").mockImplementation(() => undefined)
  const exit = vi.spyOn(process, "exit").mockReturnValue(undefined as never)
  await import("../../senses/telegram-entry")
  listeners.get("uncaughtException")!(new Error("broke later"))
  await vi.waitFor(() => expect(exit).toHaveBeenCalledWith(1))
  expect(said).toHaveBeenCalledWith("broke later")
})

it.each([["is gone", { connected: false, send: vi.fn() }], ["never started it", { connected: true, send: undefined }]])("still exits when the daemon %s", async (_what, daemon) => {
  boot.start.mockRejectedValue(new Error("no owner on record"))
  const { send, connected } = process
  // Vitest reports over the same channel, and its worker dies if it finds it closed. So it's only closed from the error
  // being printed to the exit, with no pause between them.
  vi.spyOn(console, "error").mockImplementation(() => { Object.assign(process, daemon) })
  const exit = vi.spyOn(process, "exit").mockImplementation((() => { Object.assign(process, { send, connected }) }) as never)
  try {
    await import("../../senses/telegram-entry")
    await vi.waitFor(() => expect(exit).toHaveBeenCalledWith(1))
    expect(console.error).toHaveBeenCalledWith("no owner on record")
    if (daemon.send) expect(daemon.send).not.toHaveBeenCalled()
  } finally {
    Object.assign(process, { send, connected })
  }
})
