import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

const nerves = vi.hoisted(() => ({ events: [] as Array<{ event: string; level?: string; meta?: Record<string, unknown> }> }))
vi.mock("../../../nerves/runtime", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../nerves/runtime")>()
  return { ...actual, emitNervesEvent: (event: { event: string; level?: string; meta?: Record<string, unknown> }) => { nerves.events.push(event); actual.emitNervesEvent(event as never) } }
})

import {
  ExternalEventAdoptionError,
  advanceExternalEventsFromAwait,
  claimExternalEvent,
  listExternalEventStatus,
  prepareProductExternalEvents,
  readExternalEventRecord,
  recordExternalEvent,
} from "../../../heart/external-events/router"
import { loadProduct } from "../../../heart/product/active"
import { useSampleProduct } from "../../test-helpers/sample-product"

const roots: string[] = []
function eventRoot(): string {
  const value = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "product-events-")))
  roots.push(value)
  return value
}
afterEach(() => {
  prepareProductExternalEvents("/nonexistent", [])
  nerves.events.length = 0
  for (const value of roots.splice(0)) fs.rmSync(value, { recursive: true, force: true })
})

function oldRecord(root: string, eventId = "evt-1") {
  return recordExternalEvent({ agent: "old-caretaker", source: "house-health", eventType: "health.observed", eventId }, { root, now: () => "2026-11-26T00:00:00.000Z" })
}

describe("the running agent adopts events saved under its other name", () => {
  useSampleProduct()
  it("moves the other name's folder to the running agent, and its records read as the running agent's", () => {
    const root = eventRoot()
    const saved = oldRecord(root)
    const raw = fs.readFileSync(saved.recordPath, "utf8")

    expect(prepareProductExternalEvents(root, ["caretaker", "slugger"])).toBe("adopted")
    expect(fs.existsSync(path.join(root, "old-caretaker"))).toBe(false)
    const moved = path.join(root, "caretaker", "house-health", "evt-1.json")
    // The file is moved as is: its `agent` field still says old-caretaker.
    expect(fs.readFileSync(moved, "utf8")).toBe(raw)
    expect(readExternalEventRecord(moved)).toMatchObject({ agent: "caretaker", recordPath: moved })
    expect(listExternalEventStatus(root)).toEqual([expect.objectContaining({ agent: "caretaker", recordPath: moved, corrupt: false })])
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adopted" }))

    // A mutation writes the record back under the running agent.
    const claimed = claimExternalEvent(moved, { owner: "worker", expectedVersion: saved.version, expectedGeneration: saved.generation })
    expect(claimed).toMatchObject({ agent: "caretaker", recordPath: moved })
    expect(JSON.parse(fs.readFileSync(moved, "utf8"))).toMatchObject({ agent: "caretaker", recordPath: moved })
  })

  it("a rollback adopts the folder back, and a record written as caretaker reads as old-caretaker", () => {
    const root = eventRoot()
    oldRecord(root)
    prepareProductExternalEvents(root, ["caretaker"])
    const moved = path.join(root, "caretaker", "house-health", "evt-1.json")
    claimExternalEvent(moved, { owner: "worker", expectedVersion: 1, expectedGeneration: 1 })

    expect(prepareProductExternalEvents(root, ["old-caretaker"])).toBe("adopted")
    const back = path.join(root, "old-caretaker", "house-health", "evt-1.json")
    expect(readExternalEventRecord(back)).toMatchObject({ agent: "old-caretaker", recordPath: back, executionState: "running" })
  })

  it("without a running agent, a record reads as the agent whose folder it sits in", () => {
    const root = eventRoot()
    oldRecord(root)
    fs.renameSync(path.join(root, "old-caretaker"), path.join(root, "caretaker"))
    const moved = path.join(root, "caretaker", "house-health", "evt-1.json")
    expect(readExternalEventRecord(moved)).toMatchObject({ agent: "caretaker", recordPath: moved })
    expect(advanceExternalEventsFromAwait(root, "caretaker", "no-such-await")).toEqual([])
  })

  it("a new event naming the other name is filed under the running agent", () => {
    const root = eventRoot()
    prepareProductExternalEvents(root, ["caretaker"])
    const record = oldRecord(root, "evt-new")
    expect(record).toMatchObject({ agent: "caretaker", recordPath: path.join(root, "caretaker", "house-health", "evt-new.json") })
    expect(fs.existsSync(path.join(root, "old-caretaker"))).toBe(false)
    // Recording the same event again after adoption keeps one record, under the running agent.
    const again = oldRecord(root, "evt-new")
    expect(again).toMatchObject({ agent: "caretaker", duplicateCount: 1 })
  })

  it("an existing record under the adopted folder is updated in place as the running agent's", () => {
    const root = eventRoot()
    oldRecord(root)
    prepareProductExternalEvents(root, ["caretaker"])
    const updated = oldRecord(root)
    expect(updated).toMatchObject({ agent: "caretaker", duplicateCount: 1, recordPath: path.join(root, "caretaker", "house-health", "evt-1.json") })
  })

  it.each([["caretaker", "old-caretaker"], ["old-caretaker", "caretaker"]] as const)("running as %s with both folders present, merges %s's folder into its own", (running, other) => {
    const root = eventRoot()
    const record = (agent: string, eventId: string, source = "house-health") => recordExternalEvent({ agent, source, eventType: "health.observed", eventId }, { root, now: () => "2026-11-26T00:00:00.000Z" })
    record(other, "evt-1")
    record(running, "evt-2")
    // The same record in both folders, byte for byte: one copy is kept.
    const shared = record(other, "evt-3")
    fs.copyFileSync(shared.recordPath, path.join(root, running, "house-health", "evt-3.json"))
    // A source only the other folder has moves over whole; a lock its daemon left is dropped.
    record(other, "evt-4", "app-store-connect")
    fs.mkdirSync(path.join(root, other, "house-health", "evt-1.json.lock"))

    expect(prepareProductExternalEvents(root, [running], () => "2026-11-26T01:00:00.000Z")).toBe("merged")
    expect(fs.existsSync(path.join(root, other))).toBe(false)
    expect(fs.readdirSync(path.join(root, running, "house-health")).sort()).toEqual(["evt-1.json", "evt-2.json", "evt-3.json"])
    expect(listExternalEventStatus(root).map((row) => [row.agent, row.eventId]).sort()).toEqual([[running, "evt-1"], [running, "evt-2"], [running, "evt-3"], [running, "evt-4"]])
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adopted", meta: expect.objectContaining({ agent: running, merging: true, moved: 2 }) }))
  })

  const NOW = "2026-11-26T01:00:00.000Z"
  const quarantineOf = (root: string, other: string) => path.join(root, ".adoption-conflicts", other, NOW)

  it.each([["caretaker", "old-caretaker"], ["old-caretaker", "caretaker"]] as const)("running as %s, keeps its own copy of a record both folders have and quarantines %s's, and still starts", (running, other) => {
    const root = eventRoot()
    const record = (agent: string, eventId: string, source = "house-health") => recordExternalEvent({ agent, source, eventType: "health.observed", eventId }, { root, now: () => "2026-11-26T00:00:00.000Z" })
    // The same event recorded under each name: the copies differ only in their own agent and recordPath.
    const theirs = record(other, "evt-1")
    const ours = record(running, "evt-1")
    const theirBytes = fs.readFileSync(theirs.recordPath, "utf8")
    const ourBytes = fs.readFileSync(ours.recordPath, "utf8")
    expect(theirBytes).not.toBe(ourBytes)
    // A lock-like name that is not one of the store's own lock forms is an ordinary entry, and moves.
    fs.mkdirSync(path.join(root, other, "foo.lock"))
    fs.writeFileSync(path.join(root, other, "foo.lock", "kept.txt"), "kept")
    // The store's locks are dropped with the folder.
    fs.mkdirSync(path.join(root, other, ".capacity.lock"))
    fs.writeFileSync(path.join(root, other, ".capacity.lock", "owner"), "stale")
    fs.mkdirSync(path.join(root, other, "house-health", ".capacity.lock"))

    expect(prepareProductExternalEvents(root, [running], () => NOW)).toBe("merged")
    expect(fs.existsSync(path.join(root, other))).toBe(false)
    expect(fs.readFileSync(ours.recordPath, "utf8")).toBe(ourBytes)
    expect(fs.readFileSync(path.join(quarantineOf(root, other), "house-health", "evt-1.json"), "utf8")).toBe(theirBytes)
    expect(fs.readFileSync(path.join(root, running, "foo.lock", "kept.txt"), "utf8")).toBe("kept")
    expect(fs.existsSync(path.join(root, running, ".capacity.lock"))).toBe(false)
    // The quarantine folder is not read as an agent.
    expect(listExternalEventStatus(root).map((row) => [row.agent, row.eventId])).toEqual([[running, "evt-1"]])
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adoption_quarantined", level: "warn", meta: expect.objectContaining({ agent: running, quarantined: 1, quarantine: quarantineOf(root, other) }) }))
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adopted", meta: expect.objectContaining({ merging: true, moved: 1, quarantined: 1 }) }))
  })

  it("quarantines a link, or a folder where the other has a file, without stopping the start", () => {
    const root = eventRoot()
    const saved = oldRecord(root)
    recordExternalEvent({ agent: "caretaker", source: "house-health", eventType: "health.observed", eventId: "evt-2" }, { root })
    fs.symlinkSync(saved.recordPath, path.join(root, "old-caretaker", "house-health", "evt-2.json"))
    fs.writeFileSync(path.join(root, "caretaker", "app-store-connect"), "not a folder")
    fs.mkdirSync(path.join(root, "old-caretaker", "app-store-connect"))
    fs.mkdirSync(path.join(root, "caretaker", "house-health", "evt-1.json"))

    expect(prepareProductExternalEvents(root, ["caretaker"], () => NOW)).toBe("merged")
    const quarantine = quarantineOf(root, "old-caretaker")
    expect(fs.lstatSync(path.join(quarantine, "house-health", "evt-2.json")).isSymbolicLink()).toBe(true)
    expect(fs.lstatSync(path.join(quarantine, "app-store-connect")).isDirectory()).toBe(true)
    expect(fs.lstatSync(path.join(quarantine, "house-health", "evt-1.json")).isFile()).toBe(true)
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adoption_quarantined", meta: expect.objectContaining({ quarantined: 3 }) }))
  })

  it("combines the replay manifests, keeping a quarantined privileged record's envelope refused", () => {
    const root = eventRoot()
    const watch = (agent: string) => path.join(root, agent, "house-watch")
    const manifest = (agent: string, observedCount: number) => ({ schemaVersion: 1, agent, source: "house-watch", algorithm: "sha256-bloom-v1", bitCount: 65_536, hashCount: 7, bits: Buffer.alloc(8192).toString("base64"), observedCount, updatedAt: "2026-11-26T00:00:00.000Z" })
    for (const agent of ["old-caretaker", "caretaker"]) {
      fs.mkdirSync(watch(agent), { recursive: true })
      fs.writeFileSync(path.join(watch(agent), ".privileged-replay-manifest.json"), JSON.stringify(manifest(agent, agent === "caretaker" ? 2 : 3)))
      fs.writeFileSync(path.join(watch(agent), "evt-nonce.json"), JSON.stringify({ agent, privilegedIngressNonce: "nonce-1" }))
      fs.writeFileSync(path.join(watch(agent), "evt-plain.json"), JSON.stringify({ agent }))
      fs.writeFileSync(path.join(watch(agent), "evt-corrupt.json"), `{${agent}`)
    }
    expect(prepareProductExternalEvents(root, ["caretaker"], () => NOW)).toBe("merged")
    const combined = JSON.parse(fs.readFileSync(path.join(watch("caretaker"), ".privileged-replay-manifest.json"), "utf8"))
    // 2 + 3 from the two manifests, and one more for the quarantined record's nonce.
    expect(combined).toMatchObject({ agent: "caretaker", observedCount: 6, updatedAt: NOW })
    expect(fs.readdirSync(path.join(quarantineOf(root, "old-caretaker"), "house-watch")).sort()).toEqual(["evt-corrupt.json", "evt-nonce.json", "evt-plain.json"])
  })

  it.each(["caretaker", "old-caretaker"] as const)("quarantines the other manifest when the %s copy is corrupt, rather than stopping the start", (corrupt) => {
    const root = eventRoot()
    for (const agent of ["old-caretaker", "caretaker"]) {
      fs.mkdirSync(path.join(root, agent, "house-watch"), { recursive: true })
      fs.writeFileSync(path.join(root, agent, "house-watch", ".privileged-replay-manifest.json"), agent === corrupt ? "{not json" : JSON.stringify({ schemaVersion: 1, agent, source: "house-watch", algorithm: "sha256-bloom-v1", bitCount: 65_536, hashCount: 7, bits: Buffer.alloc(8192).toString("base64"), observedCount: 1, updatedAt: "2026-11-26T00:00:00.000Z" }))
    }
    const running = fs.readFileSync(path.join(root, "caretaker", "house-watch", ".privileged-replay-manifest.json"), "utf8")
    expect(prepareProductExternalEvents(root, ["caretaker"], () => NOW)).toBe("merged")
    expect(fs.readFileSync(path.join(root, "caretaker", "house-watch", ".privileged-replay-manifest.json"), "utf8")).toBe(running)
    expect(fs.existsSync(path.join(quarantineOf(root, "old-caretaker"), "house-watch", ".privileged-replay-manifest.json"))).toBe(true)
  })

  it.each([["a symlink", true], ["a file", false]] as const)("leaves the other name's entry alone when it is %s, warns, and starts", (_kind, symlink) => {
    const root = eventRoot()
    const elsewhere = path.join(root, "elsewhere")
    fs.mkdirSync(path.join(elsewhere, "house-health"), { recursive: true })
    if (symlink) fs.symlinkSync(elsewhere, path.join(root, "old-caretaker"))
    else fs.writeFileSync(path.join(root, "old-caretaker"), "not a folder")
    expect(prepareProductExternalEvents(root, ["caretaker"])).toBe("skipped")
    expect(fs.lstatSync(path.join(root, "old-caretaker")).isSymbolicLink()).toBe(symlink)
    expect(fs.existsSync(path.join(elsewhere, "house-health"))).toBe(true)
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adoption_skipped", level: "warn", meta: expect.objectContaining({ symlink }) }))
  })

  it("fails the start, naming the container and host paths, when a record cannot be moved into quarantine", () => {
    const root = eventRoot()
    oldRecord(root)
    recordExternalEvent({ agent: "caretaker", source: "house-health", eventType: "health.observed", eventId: "evt-1" }, { root })
    fs.writeFileSync(path.join(root, ".adoption-conflicts"), "in the way")
    expect(() => prepareProductExternalEvents(root, ["caretaker"], () => NOW)).toThrow(ExternalEventAdoptionError)
    let message = ""
    try { prepareProductExternalEvents(root, ["caretaker"], () => NOW) } catch (error) { message = (error as Error).message }
    expect(message).toContain(`merging ${path.join(root, "old-caretaker")} into ${path.join(root, "caretaker")} failed`)
    expect(message).toContain(`agent-runnable: move what is left in ${path.join(root, "old-caretaker")}`)
    expect(message).toContain("/srv/sample/external-events/old-caretaker")
    expect(message).toContain(`/srv/sample/external-events/.adoption-conflicts/old-caretaker/${NOW}`)
    expect(fs.existsSync(path.join(root, "old-caretaker", "house-health", "evt-1.json"))).toBe(true)
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adoption_failed", level: "error", meta: expect.objectContaining({ agent: "caretaker", merging: true, error: expect.any(String) }) }))
  })

  it("does nothing with no product agent, or with nothing under the other name", () => {
    const root = eventRoot()
    oldRecord(root)
    expect(prepareProductExternalEvents(root, ["slugger"])).toBe("none")
    expect(prepareProductExternalEvents(root, ["old-caretaker"])).toBe("none")
    expect(prepareProductExternalEvents(root, ["old-caretaker", "caretaker"])).toBe("none")
    expect(fs.existsSync(path.join(root, "old-caretaker"))).toBe(true)
    expect(readExternalEventRecord(path.join(root, "old-caretaker", "house-health", "evt-1.json")).agent).toBe("old-caretaker")
  })

  it("fails, with an error event, when the folder cannot be moved", () => {
    const root = eventRoot()
    oldRecord(root)
    fs.chmodSync(root, 0o555)
    try {
      expect(() => prepareProductExternalEvents(root, ["caretaker"])).toThrow(/moving .*old-caretaker into .*caretaker failed/u)
    } finally { fs.chmodSync(root, 0o755) }
    expect(nerves.events).toContainEqual(expect.objectContaining({ event: "daemon.external_events_adoption_failed", level: "error", meta: expect.objectContaining({ merging: false, error: expect.any(String) }) }))
    expect(fs.existsSync(path.join(root, "old-caretaker"))).toBe(true)
  })

  it("still refuses a record that is not where its identity says", () => {
    const root = eventRoot()
    const saved = oldRecord(root)
    const elsewhere = path.join(root, "slugger", "house-health", "evt-1.json")
    fs.mkdirSync(path.dirname(elsewhere), { recursive: true })
    fs.copyFileSync(saved.recordPath, elsewhere)
    expect(() => readExternalEventRecord(elsewhere)).toThrow(/identity is invalid/u)
    const otherEvent = path.join(root, "caretaker", "house-health", "evt-9.json")
    fs.mkdirSync(path.dirname(otherEvent), { recursive: true })
    fs.copyFileSync(saved.recordPath, otherEvent)
    expect(() => readExternalEventRecord(otherEvent)).toThrow(/identity is invalid/u)
  })

  it("names only the container's paths when the product doesn't say where its host keeps them", () => {
    const root = eventRoot()
    loadProduct("/opt/example/dist/product.js", () => ({ product: { seamVersion: 1, id: "example", agents: ["helper", "former"] } }))
    fs.mkdirSync(path.join(root, "helper"), { recursive: true })
    fs.writeFileSync(path.join(root, "helper", "same"), "mine")
    fs.mkdirSync(path.join(root, "former"))
    fs.writeFileSync(path.join(root, "former", "same"), "theirs")
    fs.writeFileSync(path.join(root, ".adoption-conflicts"), "in the way")
    let message = ""
    try { prepareProductExternalEvents(root, ["helper"], () => NOW) } catch (error) { message = (error as Error).message }
    expect(message).toMatch(/^External events need attention: merging /u)
    expect(message).not.toContain("on the host")
  })

  it("has nothing to adopt when the product's agent has only one name", () => {
    const root = eventRoot()
    loadProduct("/opt/example/dist/product.js", () => ({ product: { seamVersion: 1, id: "example", agents: ["helper"] } }))
    fs.mkdirSync(path.join(root, "old-caretaker"), { recursive: true })
    expect(prepareProductExternalEvents(root, ["helper"])).toBe("none")
    expect(fs.existsSync(path.join(root, "old-caretaker"))).toBe(true)
  })
})
