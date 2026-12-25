import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { openDatabase } from "../../heart/sqlite"

const mockEmitNervesEvent = vi.fn()
vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: (...args: any[]) => mockEmitNervesEvent(...args),
}))
vi.mock("fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("fs")>()
  return { ...actual, readFileSync: vi.fn(actual.readFileSync), fsyncSync: vi.fn(actual.fsyncSync) }
})

import {
  getMachineIdentityPath,
  loadOrCreateMachineIdentity,
  readMachineIdentity,
  type MachineIdentity,
} from "../../heart/machine-identity"

function emitTestEvent(testName: string): void {
  mockEmitNervesEvent({
    component: "test",
    event: "test.case",
    message: testName,
    meta: {},
  })
}

describe("machine identity", () => {
  let homeDir: string

  beforeEach(() => {
    homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-machine-home-"))
    mockEmitNervesEvent.mockClear()
  })

  afterEach(() => {
    fs.rmSync(homeDir, { recursive: true, force: true })
  })

  function putIdentity(record: unknown): string {
    const file = getMachineIdentityPath(homeDir)
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, JSON.stringify(record))
    return file
  }

  it("reads the exact ouro-v2 writer output without changing the file", () => {
    emitTestEvent("machine identity v2 writer")
    const file = getMachineIdentityPath(homeDir)
    fs.mkdirSync(path.dirname(file), { recursive: true })
    // The Rust writer test compares its file byte for byte with this fixture.
    fs.copyFileSync("engine/crates/ouro-core/tests/fixtures/machine.json", file)
    const before = fs.readFileSync(file)
    const identity = loadOrCreateMachineIdentity({ homeDir, hostname: () => "unit-host" })
    expect(identity.machineId).toBe("machine_000102030405060708090a0b0c0d0e0f")
    expect(identity.createdAt).toBe("2026-04-12T17:40:00.123Z")
    expect(identity.updatedAt).toBe(identity.createdAt)
    expect(readMachineIdentity(homeDir)).toEqual(identity)
    expect(fs.readFileSync(file)).toEqual(before)
  })

  it("recognizes the old undated v2 file read-only, then fills both dates once", () => {
    emitTestEvent("machine identity undated v2")
    const original = { schemaVersion: 1, machineId: "machine_0123", hostnameAliases: ["old-host", "unit-host"] }
    const file = putIdentity(original)
    expect(readMachineIdentity(homeDir)?.machineId).toBe(original.machineId)
    expect(JSON.parse(fs.readFileSync(file, "utf8"))).toEqual(original)

    const time = "2026-04-12T17:40:00.000Z"
    const deps = { homeDir, hostname: () => "unit-host", now: () => new Date(time) }
    const repaired = loadOrCreateMachineIdentity(deps)
    expect(repaired).toEqual({ ...original, createdAt: time, updatedAt: time })
    expect(JSON.parse(fs.readFileSync(file, "utf8"))).toEqual(repaired)
    fs.utimesSync(file, 1, 1)
    expect(loadOrCreateMachineIdentity({ ...deps, now: () => new Date("2026-12-25") })).toEqual(repaired)
    expect(fs.statSync(file).mtimeMs).toBe(1000)
  })

  it("keeps the ID and known dates when other metadata is missing or invalid", () => {
    emitTestEvent("machine identity incomplete metadata")
    const early = "2026-04-01T00:00:00.000Z"
    const now = "2026-04-12T17:40:00.000Z"
    const deps = { homeDir, hostname: () => "", now: () => new Date(now) }
    const file = putIdentity({ machineId: "machine_here", createdAt: early, updatedAt: " " })
    expect(loadOrCreateMachineIdentity(deps)).toEqual({
      schemaVersion: 1, machineId: "machine_here", createdAt: early, updatedAt: now, hostnameAliases: [],
    })
    putIdentity({ machine_id: " machine_here ", createdAt: 7, updatedAt: early, hostnameAliases: [" old ", "old", 1] })
    const repaired = loadOrCreateMachineIdentity(deps)
    expect(repaired).toEqual({
      schemaVersion: 1, machineId: "machine_here", createdAt: early, updatedAt: early, hostnameAliases: ["old"],
    })
    expect(JSON.parse(fs.readFileSync(file, "utf8"))).toMatchObject(repaired)
  })

  it("does not replace an identity on a read error or a failed repair", () => {
    emitTestEvent("machine identity I/O failure")
    const file = putIdentity({ machineId: "machine_keep" })
    const before = fs.readFileSync(file)
    const deps = { homeDir, hostname: () => "unit-host" }
    vi.mocked(fs.readFileSync).mockImplementationOnce(() => { throw Object.assign(new Error("read failed"), { code: "EIO" }) })
    expect(() => loadOrCreateMachineIdentity(deps)).toThrow("read failed")
    expect(fs.readFileSync(file)).toEqual(before)
    vi.mocked(fs.fsyncSync).mockImplementationOnce(() => { throw new Error("disk full") })
    expect(() => loadOrCreateMachineIdentity(deps)).toThrow("disk full")
    expect(fs.readFileSync(file)).toEqual(before)
    expect(loadOrCreateMachineIdentity(deps).machineId).toBe("machine_keep")
  })

  it("does not overwrite an identity another process created during first use", () => {
    emitTestEvent("machine identity concurrent creation")
    const loaded = loadOrCreateMachineIdentity({
      homeDir,
      hostname: () => "unit-host",
      randomId: () => {
        putIdentity({ schemaVersion: 1, machineId: "machine_first", hostnameAliases: ["unit-host"] })
        return "machine_second"
      },
    })
    expect(loaded.machineId).toBe("machine_first")
    expect(readMachineIdentity(homeDir)?.machineId).toBe("machine_first")
  })

  it.each([
    ["an ID-less record", {}],
    ["an alias update", { machineId: "machine_first", hostnameAliases: ["old-host"] }],
  ])("rereads %s after another writer has repaired it", (_, stale) => {
    emitTestEvent("machine identity concurrent repair")
    const file = putIdentity(stale)
    const snapshot = fs.readFileSync(file, "utf8")
    const winner = {
      schemaVersion: 1, machineId: "machine_first", hostnameAliases: ["old-host", "first-host"],
      createdAt: "2026-04-12T17:40:00.000Z", updatedAt: "2026-04-12T17:45:00.000Z",
    }
    vi.mocked(fs.readFileSync).mockImplementationOnce(() => {
      putIdentity(winner)
      return snapshot
    })
    const loaded = loadOrCreateMachineIdentity({
      homeDir, hostname: () => "second-host", randomId: () => "machine_second",
      now: () => new Date("2026-04-12T18:00:00.000Z"),
    })
    expect(loaded).toEqual({
      ...winner, hostnameAliases: ["old-host", "first-host", "second-host"], updatedAt: "2026-04-12T18:00:00.000Z",
    })
    expect(readMachineIdentity(homeDir)).toEqual(loaded)
  })

  it("excludes a second repair until the new ID has been published", () => {
    emitTestEvent("machine identity repair coordination")
    const file = putIdentity({})
    const other = openDatabase(`${file}.lock`, { timeout: 0 })
    try {
      const loaded = loadOrCreateMachineIdentity({
        homeDir, hostname: () => "unit-host",
        randomId: () => {
          expect(() => other.exec("BEGIN IMMEDIATE")).toThrow(/locked/)
          return "machine_winner"
        },
      })
      other.exec("BEGIN IMMEDIATE")
      expect(readMachineIdentity(homeDir)?.machineId).toBe(loaded.machineId)
    } finally {
      other.close()
    }
  })

  it("keeps valid dates and hostname history when only the ID needs creating", () => {
    emitTestEvent("machine identity missing id metadata")
    const dates = { createdAt: "2026-04-10T09:00:00.000Z", updatedAt: "2026-04-11T10:00:00.000Z" }
    const file = putIdentity({ ...dates, machineId: " ", hostnameAliases: [" old ", 7, "old", "prior"] })
    expect(readMachineIdentity(homeDir)).toBeNull()
    const deps = { homeDir, hostname: () => "unit-host", randomId: () => "machine_new" }
    const identity = loadOrCreateMachineIdentity(deps)
    expect(identity).toEqual({
      ...dates, schemaVersion: 1, machineId: "machine_new", hostnameAliases: ["old", "prior", "unit-host"],
    })
    expect(JSON.parse(fs.readFileSync(file, "utf8"))).toEqual(identity)
    expect(loadOrCreateMachineIdentity({ ...deps, randomId: () => "machine_wrong" })).toEqual(identity)
  })

  it("leaves a completed repair alone when the other writer already added this host", () => {
    emitTestEvent("machine identity repair already complete")
    const file = putIdentity({
      schemaVersion: 1, machineId: "machine_first", hostnameAliases: ["unit-host"],
      createdAt: "2026-04-12T17:40:00.000Z", updatedAt: "2026-04-12T17:45:00.000Z",
    })
    fs.utimesSync(file, 1, 1)
    vi.mocked(fs.readFileSync).mockReturnValueOnce("{}")
    const loaded = loadOrCreateMachineIdentity({ homeDir, hostname: () => "unit-host" })
    expect(loaded.machineId).toBe("machine_first")
    expect(fs.statSync(file).mtimeMs).toBe(1000)
  })

  it("reports a failed first write without leaving a partial machine file", () => {
    emitTestEvent("machine identity failed creation")
    vi.mocked(fs.fsyncSync).mockImplementationOnce(() => { throw new Error("disk full") })
    expect(() => loadOrCreateMachineIdentity({ homeDir, hostname: () => "unit-host" })).toThrow("disk full")
    expect(fs.readdirSync(path.dirname(getMachineIdentityPath(homeDir)))).toEqual([])
  })

  it("uses a stable machine.json path under the Ouro CLI home", () => {
    emitTestEvent("machine identity path")
    expect(getMachineIdentityPath(homeDir)).toBe(path.join(homeDir, ".ouro-cli", "machine.json"))
  })

  it("creates a random machine id that is not derived from hostname", () => {
    emitTestEvent("machine identity creates random id")
    const now = new Date("2026-04-12T17:40:00.000Z")

    const identity = loadOrCreateMachineIdentity({
      homeDir,
      now: () => now,
      hostname: () => "ari-macbook",
      randomId: () => "machine_random_123",
    })

    expect(identity).toEqual({
      schemaVersion: 1,
      machineId: "machine_random_123",
      createdAt: now.toISOString(),
      updatedAt: now.toISOString(),
      hostnameAliases: ["ari-macbook"],
    })
    expect(identity.machineId).not.toContain("ari-macbook")
    expect(fs.existsSync(getMachineIdentityPath(homeDir))).toBe(true)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      component: "config/identity",
      event: "config.machine_identity_created",
    }))
  })

  it("reads an identity without creating or repairing one", () => {
    emitTestEvent("machine identity read only")
    expect(readMachineIdentity(homeDir)).toBeNull()
    expect(fs.existsSync(getMachineIdentityPath(homeDir))).toBe(false)
    fs.mkdirSync(path.dirname(getMachineIdentityPath(homeDir)), { recursive: true })
    fs.writeFileSync(getMachineIdentityPath(homeDir), "{\"schemaVersion\":2}")
    expect(readMachineIdentity(homeDir)).toBeNull()
    expect(fs.readFileSync(getMachineIdentityPath(homeDir), "utf-8")).toBe("{\"schemaVersion\":2}")
  })

  it("creates a default random id when no id factory is provided", () => {
    emitTestEvent("machine identity default random id")
    const identity = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T17:45:00.000Z"),
      hostname: () => "",
    })

    expect(identity.machineId).toMatch(/^machine_[0-9a-f-]+$/)
    expect(identity.hostnameAliases).toEqual([])
  })

  it("falls back to the default home and hostname helpers when omitted", async () => {
    emitTestEvent("machine identity default home and hostname")
    vi.resetModules()
    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeDir,
        hostname: () => "default-host",
      }
    })
    try {
      const { loadOrCreateMachineIdentity: loadWithDefaultOs, readMachineIdentity: readWithDefaultOs } = await import("../../heart/machine-identity")
      expect(readWithDefaultOs()).toBeNull()
      const identity = loadWithDefaultOs({
        now: () => new Date("2026-04-12T17:46:00.000Z"),
        randomId: () => "machine_default_helpers",
      })

      expect(identity.machineId).toBe("machine_default_helpers")
      expect(identity.hostnameAliases).toEqual(["default-host"])
      expect(readWithDefaultOs()).toEqual(identity)
    } finally {
      vi.doUnmock("os")
      vi.resetModules()
    }
  })

  it("falls back to a generated id when the injected id is empty", () => {
    emitTestEvent("machine identity empty injected id")
    const identity = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T17:47:00.000Z"),
      hostname: () => "empty-id-host",
      randomId: () => "   ",
    })

    expect(identity.machineId).toMatch(/^machine_[0-9a-f-]+$/)
    expect(identity.hostnameAliases).toEqual(["empty-id-host"])
  })

  it("uses the current time when no clock is injected", () => {
    emitTestEvent("machine identity default clock")
    const identity = loadOrCreateMachineIdentity({
      homeDir,
      hostname: () => "clock-host",
      randomId: () => "machine_default_clock",
    })

    expect(Number.isNaN(Date.parse(identity.createdAt))).toBe(false)
    expect(identity.updatedAt).toBe(identity.createdAt)
  })

  it("survives hostname changes and records new aliases", () => {
    emitTestEvent("machine identity hostname aliases")
    const first = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T17:40:00.000Z"),
      hostname: () => "old-host",
      randomId: () => "machine_random_123",
    })

    const second = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T18:00:00.000Z"),
      hostname: () => "new-host",
      randomId: () => "machine_random_should_not_be_used",
    })

    expect(second.machineId).toBe(first.machineId)
    expect(second.hostnameAliases).toEqual(["old-host", "new-host"])
    expect(second.updatedAt).toBe("2026-04-12T18:00:00.000Z")
  })

  it("loads an existing identity without rewriting when hostname is already known", () => {
    emitTestEvent("machine identity stable load")
    const machinePath = getMachineIdentityPath(homeDir)
    const identity: MachineIdentity = {
      schemaVersion: 1,
      machineId: "machine_existing",
      createdAt: "2026-04-12T17:00:00.000Z",
      updatedAt: "2026-04-12T17:00:00.000Z",
      hostnameAliases: ["same-host"],
    }
    fs.mkdirSync(path.dirname(machinePath), { recursive: true })
    fs.writeFileSync(machinePath, `${JSON.stringify(identity, null, 2)}\n`, "utf-8")
    const before = fs.statSync(machinePath).mtimeMs

    const loaded = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T18:00:00.000Z"),
      hostname: () => "same-host",
      randomId: () => "machine_unused",
    })

    expect(loaded).toEqual(identity)
    expect(fs.statSync(machinePath).mtimeMs).toBe(before)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      component: "config/identity",
      event: "config.machine_identity_loaded",
    }))
  })

  it("normalizes existing hostname aliases when loading", () => {
    emitTestEvent("machine identity normalizes aliases")
    const machinePath = getMachineIdentityPath(homeDir)
    const identity = {
      schemaVersion: 1,
      machineId: "machine_existing",
      createdAt: "2026-04-12T17:00:00.000Z",
      updatedAt: "2026-04-12T17:00:00.000Z",
      hostnameAliases: [" same-host ", "same-host", "", 17, "other-host"],
    }
    fs.mkdirSync(path.dirname(machinePath), { recursive: true })
    fs.writeFileSync(machinePath, `${JSON.stringify(identity, null, 2)}\n`, "utf-8")

    const loaded = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T18:00:00.000Z"),
      hostname: () => "same-host",
      randomId: () => "machine_unused",
    })

    expect(loaded.hostnameAliases).toEqual(["same-host", "other-host"])
  })

  it("replaces corrupt machine files with a new valid identity", () => {
    emitTestEvent("machine identity corrupt file")
    const machinePath = getMachineIdentityPath(homeDir)
    fs.mkdirSync(path.dirname(machinePath), { recursive: true })
    fs.writeFileSync(machinePath, "not json{{{", "utf-8")

    const identity = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T19:00:00.000Z"),
      hostname: () => "repair-host",
      randomId: () => "machine_repaired",
    })

    expect(identity.machineId).toBe("machine_repaired")
    expect(identity.hostnameAliases).toEqual(["repair-host"])
    expect(JSON.parse(fs.readFileSync(machinePath, "utf-8"))).toEqual(identity)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      component: "config/identity",
      event: "config.machine_identity_invalid",
    }))
  })

  it("replaces malformed machine identity JSON with a new valid identity", () => {
    emitTestEvent("machine identity malformed object")
    const machinePath = getMachineIdentityPath(homeDir)
    fs.mkdirSync(path.dirname(machinePath), { recursive: true })
    fs.writeFileSync(machinePath, JSON.stringify({ schemaVersion: 1, machineId: "" }), "utf-8")

    const identity = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T20:00:00.000Z"),
      hostname: () => "repair-host",
      randomId: () => "machine_repaired_from_object",
    })

    expect(identity.machineId).toBe("machine_repaired_from_object")
    expect(identity.hostnameAliases).toEqual(["repair-host"])
  })

  it("replaces non-object machine identity JSON with a new valid identity", () => {
    emitTestEvent("machine identity non-object json")
    const machinePath = getMachineIdentityPath(homeDir)
    fs.mkdirSync(path.dirname(machinePath), { recursive: true })
    fs.writeFileSync(machinePath, "[]", "utf-8")

    const identity = loadOrCreateMachineIdentity({
      homeDir,
      now: () => new Date("2026-04-12T20:30:00.000Z"),
      hostname: () => "repair-host",
      randomId: () => "machine_repaired_from_array",
    })

    expect(identity.machineId).toBe("machine_repaired_from_array")
  })
})
