import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
const renameFailure = vi.hoisted(() => ({ next: false }))
vi.mock("node:fs", async () => {
  const actual = await vi.importActual<typeof import("node:fs")>("node:fs")
  return {
    ...actual,
    renameSync: (...args: Parameters<typeof actual.renameSync>) => {
      if (renameFailure.next) { renameFailure.next = false; throw new Error("crash before rename") }
      return actual.renameSync(...args)
    },
  }
})
import { emitNervesEvent } from "../../nerves/runtime"

vi.mock("../../nerves/runtime", async () => {
  const actual = await vi.importActual<typeof import("../../nerves/runtime")>("../../nerves/runtime")
  return { ...actual, emitNervesEvent: vi.fn((event: Parameters<typeof actual.emitNervesEvent>[0]) => actual.emitNervesEvent(event)) }
})

import { generateTimestampId, readJsonDir, readJsonFile, readJsonFileOrThrow, writeJsonFile } from "../../arc/json-store"

describe("arc json store", () => {
  let dir: string
  beforeEach(() => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), "arc-json-store-"))
    vi.mocked(emitNervesEvent).mockClear()
  })
  afterEach(() => {
    fs.rmSync(dir, { recursive: true, force: true })
  })

  it("makes ids that do not collide within one millisecond", () => {
    vi.spyOn(Date, "now").mockReturnValue(1_700_000_000_000)
    const ids = new Set(Array.from({ length: 500 }, () => generateTimestampId("care")))
    vi.restoreAllMocks()
    expect(ids.size).toBe(500)
    expect([...ids][0]).toMatch(/^care-1700000000000-[0-9a-f]{12}$/)
    expect(generateTimestampId()).toMatch(/^\d+-[0-9a-f]{12}$/)
  })

  it("writes through a temp file and leaves the old record whole when the write fails", () => {
    writeJsonFile(path.join(dir, "nested"), "a", { v: 1 })
    expect(readJsonFileOrThrow(path.join(dir, "nested"), "a", "record")).toEqual({ v: 1 })
    renameFailure.next = true
    expect(() => writeJsonFile(path.join(dir, "nested"), "a", { v: 2 })).toThrow("crash before rename")
    expect(readJsonFile(path.join(dir, "nested"), "a")).toEqual({ v: 1 })
    expect(fs.readdirSync(path.join(dir, "nested"))).toEqual(["a.json"])
  })

  it("reports a corrupt record and skips it, leaving the file in place", () => {
    writeJsonFile(dir, "good", { ok: true })
    fs.writeFileSync(path.join(dir, "bad.json"), "{ truncated")
    expect(readJsonDir(dir)).toEqual([{ ok: true }])
    expect(fs.existsSync(path.join(dir, "bad.json"))).toBe(true)
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      event: "engine.arc_record_unreadable",
      meta: expect.objectContaining({ file: path.join(dir, "bad.json"), error: expect.any(String) }),
    }))
  })

  it("reports a single corrupt record, but a missing one is just null", () => {
    fs.writeFileSync(path.join(dir, "bad.json"), "nope")
    expect(readJsonFile(dir, "bad")).toBeNull()
    expect(emitNervesEvent).toHaveBeenCalledTimes(1)
    expect(readJsonFile(dir, "missing")).toBeNull()
    expect(emitNervesEvent).toHaveBeenCalledTimes(1)
  })

  it("reads nothing from a missing directory and throws a labelled error for a missing record", () => {
    expect(readJsonDir(path.join(dir, "none"))).toEqual([])
    expect(() => readJsonFileOrThrow(dir, "x", "Care")).toThrow("Care not found: x")
  })
})
