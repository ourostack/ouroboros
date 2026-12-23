import { createHash } from "node:crypto"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest"

// Hardware fsync barriers and OS boot/process probes are tested in steward-policy, atomic-file,
// session-transaction, and habit-lifecycle durability suites. These tests write ephemeral per-test
// temp dirs; skipping hardware flushes and memoizing this worker's immutable boot/process identity
// preserves real file writes, atomic renames, permissions, and SQLite transactions without fsync storms.
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>()
  const fsyncSync = () => undefined
  return { ...actual, fsyncSync, default: { ...actual, fsyncSync } }
})
vi.mock("fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>()
  const fsyncSync = () => undefined
  return { ...actual, fsyncSync, default: { ...actual, fsyncSync } }
})
vi.mock("../../heart/sqlite", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../heart/sqlite")>()
  return {
    ...actual,
    openDatabase: (filename: string, options?: Parameters<typeof actual.openDatabase>[1]) => {
      const database = actual.openDatabase(filename, options)
      if (!options?.readonly) {
        database.pragma("synchronous = OFF")
        if (filename.endsWith(".turn.lock")) database.pragma("journal_mode = MEMORY")
      }
      return database
    },
  }
})
vi.mock("../../heart/habits/habit-lifecycle", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../heart/habits/habit-lifecycle")>()
  let cachedBootIdentity: string | undefined
  let cachedSelfStartedAt: string | null | undefined
  return {
    ...actual,
    probeHabitBootIdentity: (deps?: Parameters<typeof actual.probeHabitBootIdentity>[0]) => {
      if (deps && Object.keys(deps).length > 0) return actual.probeHabitBootIdentity(deps)
      cachedBootIdentity ??= actual.probeHabitBootIdentity()
      return cachedBootIdentity
    },
    probeHabitProcessStartedAt: (pid: number, deps?: Parameters<typeof actual.probeHabitProcessStartedAt>[1]) => {
      if (pid !== process.pid || (deps && Object.keys(deps).length > 0)) return actual.probeHabitProcessStartedAt(pid, deps)
      if (cachedSelfStartedAt === undefined) cachedSelfStartedAt = actual.probeHabitProcessStartedAt(pid)
      return cachedSelfStartedAt
    },
  }
})

import { createUnraidReadTools, normalizeDockerStatus, SANCTUARY_CONTAINERS_QUERY, unraidToolDefinitions } from "../../repertoire/tools-unraid"
import { UnraidClient } from "../../repertoire/unraid-client"
import { consumeRoutineActionGrant, readStewardPolicy, transitionRoutineActionReceipt, updateStewardPolicy } from "../../heart/steward-policy"
import { approvalPolicyForInvocation, classifyApprovalForInvocation, execTool } from "../../repertoire/tools"
import { readObligations } from "../../arc/obligations"
import { claimExternalEvent, readExternalEventRecord, recordExternalEvent } from "../../heart/external-events/router"
import * as relationshipAuthorizationOwner from "../../repertoire/unraid-restart-requester"
import type { ToolContext } from "../../repertoire/tools-base"
import { useButlerProduct } from "../test-helpers/butler-product"

useButlerProduct()

const LIVE_SERVER_ID = `${"a".repeat(64)}:vars`

function root(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), "unraid-tools-routine-"))
}

function policyOwner(sessionEventId: string) {
  return {
    friendId: "ari", trustLevel: "family" as const, sessionEventId,
    authorization: { profileId: "sanctuary-owner", profileVersion: 7, requestId: `request-${sessionEventId}`, sessionKey: "telegram_owner", receiptId: `authorization-${sessionEventId}` },
  }
}

const currentOwnerRequester = { kind: "owner" as const, friendId: "ari", profileId: "sanctuary-owner", requestId: "request-2", sessionEventId: "evt-2", origin: { friendId: "ari", channel: "telegram", key: "telegram_owner" } }

function ownerContext(agentRoot: string) {
  return {
    signin: async () => undefined, agentName: "butler", agentRoot, currentSession: { ...currentOwnerRequester.origin },
    relationshipAuthorization: {
      profileId: "sanctuary-owner", requestId: "request-2", authorizedContextScopes: [], advertisedToolNames: ["unraid_restart_container"],
      actor: { friendId: "ari", trustLevel: "family" as const, sessionEventId: "evt-2" },
      authorizeTool: vi.fn<NonNullable<ToolContext["relationshipAuthorization"]>["authorizeTool"]>(async () => ({ allowed: true as const, receiptId: "relationship-1", profileVersion: 7 })),
    },
  }
}

function expectContainerOn(agentRoot: string, target: string): number {
  return updateStewardPolicy(agentRoot, {
    expectedVersion: readStewardPolicy(agentRoot).version, actor: policyOwner(`evt-on-${target}`),
    mutation: { kind: "set_desired_state", key: `container:${target}`, value: "on", provenance: "stated", source: "current owner fixture" },
  }).version
}

function installData(overrides: Record<string, unknown> = {}) {
  return {
    runtimePackageVersion: "0.1.0-alpha.798",
    packagedBundleVersion: "0.1.0-alpha.798",
    liveBundleVersion: "0.1.0-alpha.798",
    parity: "exact",
    mismatchCodes: [],
    journalState: "absent",
    ready: true,
    repair: { actor: "none", action: "none" },
    ...overrides,
  }
}

describe("Unraid typed read tools", () => {
  it("threads the shared final-read deadline into the actual GraphQL request", async () => {
    const deadline = new AbortController()
    const fetch = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
      new Response(JSON.stringify({ data: { docker: { containers: [] } } }), { status: 200 }))
    const tools = createUnraidReadTools(new UnraidClient({ endpoint: "https://host/graphql", apiKey: "fixture-read", fetch }))
    await expect(tools.listContainers(deadline.signal)).resolves.toMatchObject({ ok: true, data: { containers: [], truncated: false } })
    expect(fetch).toHaveBeenCalledExactlyOnceWith("https://host/graphql", expect.objectContaining({
      method: "POST", headers: { "x-api-key": "fixture-read", "Content-Type": "application/json" },
      body: JSON.stringify({ query: SANCTUARY_CONTAINERS_QUERY, variables: {} }),
    }))
    const requestSignal = fetch.mock.calls[0]![1]!.signal
    expect(requestSignal?.aborted).toBe(false)
    deadline.abort()
    expect(requestSignal?.aborted).toBe(true)
  })

  it("does not retry a final read after its shared deadline aborts the actual request", async () => {
    const deadline = new AbortController()
    const aborted: Array<boolean | undefined> = []
    const fetch = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      deadline.abort(new DOMException("final read deadline expired", "TimeoutError"))
      aborted.push(init?.signal?.aborted)
      throw new Error("request aborted")
    })
    const tools = createUnraidReadTools(new UnraidClient({
      endpoint: "https://host/graphql", apiKey: "fixture-read", fetch, sleep: async () => undefined,
    }))
    await expect(tools.listContainers(deadline.signal)).resolves.toMatchObject({ ok: false, error: { code: "transport", degraded: true } })
    expect(fetch).toHaveBeenCalledOnce()
    expect(aborted).toEqual([true])
    expect(fetch.mock.calls[0]![1]?.body).toBe(JSON.stringify({ query: SANCTUARY_CONTAINERS_QUERY, variables: {} }))
  })

  it("normalizes only canonical Docker state/status pairs", () => {
    expect(normalizeDockerStatus("RUNNING", "Up 2 months")).toEqual({ state: "running", exitCode: null, degraded: false })
    expect(normalizeDockerStatus("RUNNING", "Up 2 seconds (healthy)")).toEqual({ state: "running", exitCode: null, degraded: false })
    expect(normalizeDockerStatus("running", "Up About a day (health: starting)")).toEqual({ state: "running", exitCode: null, degraded: false })
    expect(normalizeDockerStatus("Exited", "Exited (0) About a year ago")).toEqual({ state: "exited", exitCode: 0, degraded: false })
    expect(normalizeDockerStatus("exited", "Restarting (7) About a week ago")).toEqual({ state: "restarting", exitCode: 7, degraded: false })
    expect(normalizeDockerStatus("EXITED", "Exited (255) 2 months ago")).toEqual({ state: "exited", exitCode: 255, degraded: false })
    expect(normalizeDockerStatus("RUNNING", "Restarting (1) 3 days ago")).toEqual({ state: "restarting", exitCode: 1, degraded: false })
    // Docker writes "About an hour" (go-units HumanDuration); 2026-11-14 a restart Ari approved was refused for it.
    expect(normalizeDockerStatus("RUNNING", "Up About an hour")).toEqual({ state: "running", exitCode: null, degraded: false })
    expect(normalizeDockerStatus("RUNNING", "Up About an hour (unhealthy)")).toEqual({ state: "running", exitCode: null, degraded: false })
    expect(normalizeDockerStatus("EXITED", "Exited (137) About an hour ago")).toEqual({ state: "exited", exitCode: 137, degraded: false })
    // Never-started containers (Docker "Created") are stopped on purpose; 2026-11-15 four of them sat as false "degraded" incidents.
    expect(normalizeDockerStatus("CREATED", "Created")).toEqual({ state: "created", exitCode: null, degraded: false })
    expect(normalizeDockerStatus("EXITED", "Created")).toEqual({ state: "created", exitCode: null, degraded: false })
    expect(normalizeDockerStatus("RUNNING", "Created")).toEqual({ state: "unknown", exitCode: null, degraded: true })
    expect(normalizeDockerStatus("RUNNING", "Up About an minute")).toEqual({ state: "unknown", exitCode: null, degraded: true })
    expect(normalizeDockerStatus("RUNNING", "up 2 hours")).toEqual({ state: "unknown", exitCode: null, degraded: true })
    expect(normalizeDockerStatus("EXITED", "Exited (01) 1 hour ago")).toEqual({ state: "unknown", exitCode: null, degraded: true })
  })

  it("maps, bounds, and sorts the fixed container query", async () => {
    const read = vi.fn(async () => ({ docker: { containers: [
      { id: "sanctuary:b", names: ["/zeta"], state: "EXITED", status: "Exited (1) 2 months ago", autoStart: false },
      { id: "sanctuary:a", names: ["alpha"], state: "RUNNING", status: "Up 2 hours (healthy)", autoStart: true },
    ] } }))
    const tools = createUnraidReadTools({ read } as any)
    await expect(tools.listContainers()).resolves.toEqual({ ok: true, data: {
      containers: [
        { id: "sanctuary:a", name: "alpha", autostart: true, state: "running", exitCode: null, degraded: false, status: "Up 2 hours (healthy)" },
        { id: "sanctuary:b", name: "zeta", autostart: false, state: "exited", exitCode: 1, degraded: false, status: "Exited (1) 2 months ago" },
      ],
      truncated: false,
    } })
    expect(read.mock.calls[0]?.[0]).toContain("query SanctuaryContainers")
  })

  it("accepts the live 129-byte Docker PrefixedID without relaxing container-name bounds", async () => {
    const id = `${"a".repeat(64)}:${"b".repeat(64)}`
    const read = vi.fn(async () => ({ docker: { containers: [
      { id, names: ["/calibre-web"], state: "EXITED", status: "Exited (255) 2 months ago", autoStart: true },
    ] } }))

    await expect(createUnraidReadTools({ read } as any).listContainers()).resolves.toMatchObject({
      ok: true,
      data: { containers: [{ id, name: "calibre-web", state: "exited", exitCode: 255 }] },
    })
  })

  it("resolves logs by exact case-sensitive name and returns the 65,536-byte recent suffix", async () => {
    const huge = "x".repeat(70_000)
    const read = vi.fn()
      .mockResolvedValueOnce({ docker: { containers: [{ id: "sanctuary:a", names: ["calibre-web"], state: "EXITED", status: "Exited (255) 2 months ago", autoStart: false }] } })
      .mockResolvedValueOnce({ docker: { logs: { containerId: "sanctuary:a", lines: [{ timestamp: "2026-08-18T00:00:00Z", message: huge }], cursor: null } } })
      .mockResolvedValueOnce({ docker: { containers: [{ id: "sanctuary:a", names: ["calibre-web"], state: "EXITED", status: "Exited (255) 2 months ago", autoStart: false }] } })
    const tools = createUnraidReadTools({ read } as any)
    const result = await tools.getContainerLogs({ container: "calibre-web", tailLines: 200 })
    expect(result).toMatchObject({ ok: true, data: { container: { id: "sanctuary:a", name: "calibre-web" }, originalBytes: 70_000, returnedBytes: 65_536, truncated: true } })
    expect((result as any).data.text).toBe("x".repeat(65_536))
    await expect(tools.getContainerLogs({ container: "Calibre-web", tailLines: 1 })).resolves.toMatchObject({ ok: false, error: { code: "not_found" } })
  })

  it("maps storage, disks, notifications, and system through fixed documents", async () => {
    const serverPrefixedId = LIVE_SERVER_ID
    const sourceIdentityDigest = createHash("sha256").update(serverPrefixedId).digest("hex")
    const read = vi.fn()
      .mockResolvedValueOnce({ vars: { id: serverPrefixedId }, array: { state: "STARTED", capacity: { kilobytes: { used: 2, free: 3, total: 5 } } }, shares: [{ id: "s1", name: "media", used: 1024, free: 1024, size: 2048 }] })
      .mockResolvedValueOnce({ disks: [{ id: "sanctuary:d1", name: "disk1", smartStatus: "PASSED", temperature: 38 }], array: { parityCheckStatus: { status: "COMPLETED", date: "2026-08-18T00:00:00Z", errors: 0, running: false } } })
      .mockResolvedValueOnce({ notifications: { list: [{ id: "n1", timestamp: "2026-08-18T00:00:00Z", importance: "WARNING", title: "Disk warm", subject: "disk1", description: "38C", type: "UNREAD" }] } })
      .mockResolvedValueOnce({ vars: { id: serverPrefixedId, name: "Sanctuary", version: "7.2.3" }, info: { os: { uptime: 1234 }, versions: { core: { unraid: "7.2.3", api: "4.37.1" } } }, array: { state: "STARTED" } })
    const tools = createUnraidReadTools({ read } as any)
    await expect(tools.getStorage()).resolves.toMatchObject({ ok: true, data: { sourceIdentityDigest, array: { usedBytes: 2048, freeBytes: 3072, usedPercent: 40 }, shares: [{ name: "media", usedBytes: 1024, freeBytes: 1024, usedPercent: 50 }] } })
    await expect(tools.getDisks()).resolves.toMatchObject({ ok: true, data: { disks: [{ id: "sanctuary:d1", name: "disk1", smart: "passed", temperatureC: 38, degraded: false }], parity: { result: "success" } } })
    await expect(tools.getNotifications()).resolves.toMatchObject({ ok: true, data: { unacknowledged: [{ id: "n1", createdAt: "2026-08-18T00:00:00.000Z", severity: "warning", title: "Disk warm", summary: "disk1\n38C", degraded: false }] } })
    await expect(tools.getSystem()).resolves.toEqual({ ok: true, data: { sourceIdentityDigest, serverName: "Sanctuary", unraidVersion: "7.2.3", apiVersion: "4.37.1", arrayState: "STARTED", uptimeSeconds: 1234, degraded: false } })
    expect(String(read.mock.calls[0]?.[0])).toContain("vars { id }")
    expect(String(read.mock.calls[3]?.[0])).toContain("vars { id name version }")
  })

  it("reports real largest shares and truthful Unmanic opportunity without inventing file savings", async () => {
    const read = vi.fn(async () => ({
      vars: { id: LIVE_SERVER_ID },
      array: { state: "STARTED", capacity: { kilobytes: { used: 2_000, free: 1_000, total: 3_000 } } },
      shares: [
        { id: "s1", name: "media", used: 900, free: 100, size: 1_000 },
        { id: "s2", name: "downloads", used: 300, free: 700, size: 1_000 },
        { id: "s4", name: "archive", used: 300, free: 700, size: 1_000 },
        { id: "s3", name: "empty", used: 0, free: 1_000, size: 1_000 },
      ],
      docker: { containers: [{ id: "Docker:unmanic", names: ["/unmanic"], state: "RUNNING", status: "Up 2 days (healthy)", autoStart: true }] },
    }))

    await expect(createUnraidReadTools({ read } as any).getStorage()).resolves.toMatchObject({
      ok: true,
      data: {
        largestCandidates: [
          { kind: "share", name: "media", usedBytes: 900 },
          { kind: "share", name: "archive", usedBytes: 300 },
          { kind: "share", name: "downloads", usedBytes: 300 },
        ],
        optimization: {
          unmanic: { state: "running", degraded: false },
          estimatedReclaimableBytes: null,
          estimateConfidence: "unavailable",
          reason: expect.stringContaining("file-level"),
        },
      },
    })
    expect(read).toHaveBeenCalledWith(expect.stringContaining("docker { containers"), {})
  })

  it("bounds largest storage candidates and degrades missing or ambiguous Unmanic status", async () => {
    const shares = Array.from({ length: 20 }, (_, index) => ({ id: `s${index}`, name: `share-${index}`, used: index, free: 100, size: 100 + index }))
    const payload = (containers: unknown[]) => ({ vars: { id: LIVE_SERVER_ID }, array: { state: "STARTED", capacity: { kilobytes: { used: 1, free: 1 } } }, shares, docker: { containers } })
    const missing = await createUnraidReadTools({ read: vi.fn(async () => payload([])) } as any).getStorage()
    expect(missing).toMatchObject({ ok: true, data: { largestCandidates: { length: 10 }, optimization: { unmanic: { state: "unknown", degraded: true } } } })
    expect((missing as any).data.largestCandidates.map((item: any) => item.usedBytes)).toEqual([19, 18, 17, 16, 15, 14, 13, 12, 11, 10])
    const ambiguous = await createUnraidReadTools({ read: vi.fn(async () => payload([
      { id: "Docker:a", names: ["unmanic"], state: "RUNNING", status: "Up 1 hour", autoStart: true },
      { id: "Docker:b", names: ["/unmanic"], state: "EXITED", status: "Exited (1) 1 hour ago", autoStart: true },
    ])) } as any).getStorage()
    expect(ambiguous).toMatchObject({ ok: true, data: { optimization: { unmanic: { state: "unknown", degraded: true } } } })
  })

  it("fails closed when the parity completion timestamp is in the future", async () => {
    const read = vi.fn(async () => ({
      disks: [],
      array: { parityCheckStatus: { status: "COMPLETED", date: "2099-01-01T00:00:00Z", errors: 0, running: false } },
    }))

    await expect(createUnraidReadTools({ read } as any).getDisks()).resolves.toMatchObject({
      ok: true,
      data: { parity: { result: "success", completedAt: "2099-01-01T00:00:00.000Z", ageHours: null, degraded: true } },
    })
  })

  it("reports parity honestly: raw status, in-progress, anchored matching and history-backed error counts", async () => {
    const date = new Date(Date.now() - 3_600_000).toISOString()
    const nearDate = new Date(Date.now() - 2 * 3_600_000).toISOString()
    const farDate = new Date(Date.now() - 100 * 3_600_000).toISOString()
    const parity = async (parityCheckStatus: Record<string, unknown>, history?: unknown) => {
      const read = vi.fn(async (query: string) => {
        if (query.includes("SanctuaryParityHistory")) {
          if (history instanceof Error) throw history
          return { parityHistory: history }
        }
        return { disks: [], array: { parityCheckStatus } }
      })
      return (await createUnraidReadTools({ read } as any).getDisks() as any).data.parity
    }
    expect(await parity({ status: "failed", date })).toMatchObject({ result: "failed", status: "failed" })
    expect(await parity({ status: "cancelled", date })).toMatchObject({ result: "failed" })
    expect(await parity({ status: "never_run", date: null })).toMatchObject({ result: "unknown", status: "never_run" })
    expect(await parity({ status: "x".repeat(100), date })).toMatchObject({ result: "unknown", status: "x".repeat(40) })
    expect(await parity({ date })).toMatchObject({ result: "unknown", status: null })
    expect(await parity({ status: "incomplete", date })).toMatchObject({ result: "unknown" })
    expect(await parity({ status: "running", date: null })).toMatchObject({ result: "in_progress", degraded: false })
    expect(await parity({ status: "paused", date })).toMatchObject({ result: "in_progress" })
    expect(await parity({ status: "completed", date, errors: 0 })).toMatchObject({ result: "success", errorsSource: "status" })
    expect(await parity({ status: "completed", date, errors: 2 })).toMatchObject({ result: "failed", errors: 2 })
    expect(await parity({ status: "completed", date }, [{ date: nearDate, errors: 0 }])).toMatchObject({ result: "success", errors: 0, errorsSource: "history" })
    expect(await parity({ status: "completed", date }, [{ date: nearDate, errors: 4 }])).toMatchObject({ result: "failed", errors: 4, errorsSource: "history" })
    expect(await parity({ status: "completed", date }, [{ date: farDate, errors: 0 }])).toMatchObject({ result: "completed", errors: null, errorsSource: "unknown", degraded: false })
    expect(await parity({ status: "completed", date }, [{ date: nearDate, errors: "bad" }])).toMatchObject({ result: "completed", errorsSource: "unknown" })
    expect(await parity({ status: "completed", date }, [{ date: "not a date", errors: 0 }])).toMatchObject({ result: "completed" })
    expect(await parity({ status: "completed", date }, [])).toMatchObject({ result: "completed" })
    expect(await parity({ status: "completed", date }, null)).toMatchObject({ result: "completed" })
    expect(await parity({ status: "completed", date }, new Error("Parity history file not found"))).toMatchObject({ result: "completed", errorsSource: "unknown" })
    expect(await parity({ status: "completed", date: null })).toMatchObject({ result: "completed", degraded: true })
  })

  it("degrades malformed and non-canonical container fields without guessing", async () => {
    expect(normalizeDockerStatus(null, null)).toEqual({ state: "unknown", exitCode: null, degraded: true })
    expect(normalizeDockerStatus(12, "Up 2 hours")).toEqual({ state: "unknown", exitCode: null, degraded: true })
    expect(normalizeDockerStatus("EXITED", "Exited (4294967296) 1 hour ago")).toEqual({ state: "unknown", exitCode: null, degraded: true })
    expect(normalizeDockerStatus("RUNNING", "Restarting (4294967296) 1 hour ago")).toEqual({ state: "unknown", exitCode: null, degraded: true })
    expect(normalizeDockerStatus("EXITED", `Exited (${"9".repeat(400)}) 1 hour ago`)).toEqual({ state: "unknown", exitCode: null, degraded: true })

    const longStatus = `${"x".repeat(252)}é${"x".repeat(20)}`
    const read = vi.fn(async () => ({ docker: { containers: [
      { id: "Docker:b", names: ["beta"], state: "RUNNING", status: longStatus },
      { id: "Docker:a", names: ["alpha"], state: "RUNNING", status: 42, autoStart: "yes" },
    ] } }))
    await expect(createUnraidReadTools({ read } as any).listContainers()).resolves.toMatchObject({
      ok: true,
      data: { containers: [
        { id: "Docker:a", name: "alpha", autostart: false, state: "unknown", degraded: true, status: "" },
        { id: "Docker:b", name: "beta", autostart: false, state: "unknown", degraded: true, status: expect.stringMatching(/\.\.\.$/) },
      ] },
    })
  })

  it.each([
    [{ docker: null }, "docker response is invalid"],
    [{ docker: { containers: {} } }, "container list is invalid"],
    [{ docker: { containers: [null] } }, "container is invalid"],
    [{ docker: { containers: [{ id: "raw", names: ["a"], state: "RUNNING", status: "Up 1 hour", autoStart: true }] } }, "prefixed ID"],
    [{ docker: { containers: [{ id: "Docker:a", names: [], state: "RUNNING", status: "Up 1 hour", autoStart: true }] } }, "names are ambiguous"],
    [{ docker: { containers: [{ id: "Docker:a", names: ["a", "b"], state: "RUNNING", status: "Up 1 hour", autoStart: true }] } }, "names are ambiguous"],
    [{ docker: { containers: [{ id: "Docker:a", names: ["bad\uFFFD"], state: "RUNNING", status: "Up 1 hour", autoStart: true }] } }, "container name is invalid"],
  ])("returns a typed failure for malformed container responses", async (payload, message) => {
    const read = vi.fn(async () => payload)
    await expect(createUnraidReadTools({ read } as any).listContainers()).resolves.toMatchObject({ ok: false, error: { code: "invalid_response", message: expect.stringContaining(message) } })
  })

  it("bounds the container list and exact outbound log requests", async () => {
    const containers = Array.from({ length: 201 }, (_, index) => ({ id: `Docker:${index}`, names: [`name-${String(index).padStart(3, "0")}`], state: "RUNNING", status: "Up 1 hour", autoStart: true }))
    const read = vi.fn()
      .mockResolvedValueOnce({ docker: { containers } })
      .mockResolvedValueOnce({ docker: { containers: [containers[0], { ...containers[0] }] } })
      .mockResolvedValueOnce({ docker: { containers: [containers[0]] } })
      .mockResolvedValueOnce({ docker: { logs: { containerId: "Docker:0", lines: [{ message: "hello" }] } } })
    const tools = createUnraidReadTools({ read } as any)
    await expect(tools.listContainers()).resolves.toMatchObject({ ok: true, data: { truncated: true, containers: { length: 200 } } })
    await expect(tools.getContainerLogs({ container: "name-000", tailLines: 1 })).resolves.toMatchObject({ ok: false, error: { code: "ambiguous" } })
    await expect(tools.getContainerLogs({ container: "name-000", tailLines: 7 })).resolves.toMatchObject({ ok: true, data: { text: "hello", truncated: false } })
    expect(read.mock.calls.at(-1)).toEqual([expect.stringContaining("query SanctuaryContainerLogs"), { id: "Docker:0", tail: 7 }])
  })

  it.each([0, 201, 1.5])("rejects invalid tail line count %s before a read", async (tailLines) => {
    const read = vi.fn()
    await expect(createUnraidReadTools({ read } as any).getContainerLogs({ container: "name", tailLines })).resolves.toMatchObject({ ok: false, error: { code: "invalid_response" } })
    expect(read).not.toHaveBeenCalled()
  })

  it("fails closed on log identity drift and malformed log lines", async () => {
    const listed = { docker: { containers: [{ id: "Docker:a", names: ["alpha"], state: "RUNNING", status: "Up 1 hour", autoStart: true }] } }
    const drift = createUnraidReadTools({ read: vi.fn().mockResolvedValueOnce(listed).mockResolvedValueOnce({ docker: { logs: { containerId: "Docker:b", lines: [] } } }) } as any)
    await expect(drift.getContainerLogs({ container: "alpha", tailLines: 1 })).resolves.toMatchObject({ ok: false, error: { code: "invalid_response" } })
    const malformed = createUnraidReadTools({ read: vi.fn().mockResolvedValueOnce(listed).mockResolvedValueOnce({ docker: { logs: { containerId: "Docker:a", lines: [null] } } }) } as any)
    await expect(malformed.getContainerLogs({ container: "alpha", tailLines: 1 })).resolves.toMatchObject({ ok: false, error: { code: "invalid_response" } })
    const failedList = createUnraidReadTools({ read: vi.fn(async () => { throw new Error("offline") }) } as any)
    await expect(failedList.getContainerLogs({ container: "alpha", tailLines: 1 })).resolves.toMatchObject({ ok: false, error: { message: "offline" } })
  })

  it("maps degraded, bounded storage data and exact storage request", async () => {
    const shares = Array.from({ length: 257 }, (_, index) => ({ name: `share-${index}`, used: index === 0 ? "10" : "bad", free: index === 0 ? 0n : null }))
    const read = vi.fn(async () => ({ vars: { id: LIVE_SERVER_ID }, array: { state: 42, capacity: { kilobytes: { used: "2", free: 0n } } }, shares }))
    const result = await createUnraidReadTools({ read } as any).getStorage()
    expect(result).toMatchObject({ ok: true, data: { array: { state: "", usedBytes: 2048, freeBytes: 0, usedPercent: 100, degraded: true }, shares: { length: 256 }, truncated: true } })
    expect((result as any).data.shares.find((share: any) => share.name === "share-0")).toMatchObject({ usedBytes: 10, freeBytes: 0, usedPercent: 100, degraded: false })
    expect(read).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("query SanctuaryStorage"), {})
  })

  it.each([
    ["getStorage", "a".repeat(64)],
    ["getStorage", `${"a".repeat(64)}:vars:extra`],
    ["getStorage", `${"a".repeat(64)}:${"x".repeat(65)}`],
    ["getSystem", "a".repeat(64)],
    ["getSystem", `${"a".repeat(64)}:vars:extra`],
    ["getSystem", `${"a".repeat(64)}:${"x".repeat(65)}`],
  ] as const)("rejects malformed, multi-colon, and oversized source identities in %s", async (method, id) => {
    const read = vi.fn(async () => ({
      vars: { id, name: "Sanctuary", version: "7.2.3" },
      array: { state: "STARTED", capacity: { kilobytes: { used: 1, free: 1 } } },
      shares: [],
      info: { os: { uptime: 1 }, versions: { core: { unraid: "7.2.3", api: "4.37.1" } } },
    }))

    await expect(createUnraidReadTools({ read } as any)[method]()).resolves.toMatchObject({
      ok: false,
      error: { code: "invalid_response" },
    })
  })

  it("returns null percentages for missing or zero capacity", async () => {
    const read = vi.fn(async () => ({ vars: { id: LIVE_SERVER_ID }, array: { state: "STARTED", capacity: { kilobytes: { used: -1, free: "bad" } } }, shares: [{ name: "empty", used: 0, free: 0 }] }))
    await expect(createUnraidReadTools({ read } as any).getStorage()).resolves.toMatchObject({ ok: true, data: { array: { usedBytes: null, freeBytes: null, usedPercent: null, degraded: true }, shares: [{ usedPercent: null, degraded: false }] } })
  })

  it("maps disk failure and unknown health branches with bounded output", async () => {
    const disks = Array.from({ length: 65 }, (_, index) => ({ id: `Disk:${index}`, name: `disk-${index}`, smartStatus: index === 0 ? "FAILED" : null, temperature: index === 0 ? 41 : Number.NaN }))
    const read = vi.fn(async () => ({ disks, array: { parityCheckStatus: { status: "completed", date: "invalid", errors: 3 } } }))
    await expect(createUnraidReadTools({ read } as any).getDisks()).resolves.toMatchObject({ ok: true, data: { disks: { length: 64 }, parity: { result: "failed", completedAt: null, ageHours: null, degraded: true }, truncated: true } })
    const result = await createUnraidReadTools({ read: vi.fn(async () => ({ disks: [{ id: "Disk:x", name: "x", smartStatus: "mystery", temperature: "hot" }], array: { parityCheckStatus: { status: "running", date: null, errors: null } } })) } as any).getDisks()
    expect(result).toMatchObject({ ok: true, data: { disks: [{ smart: "unknown", temperatureC: null, degraded: true }], parity: { result: "in_progress" } } })
  })

  it("maps and sorts degraded notifications while bounding fields", async () => {
    const long = "x".repeat(600)
    const list = Array.from({ length: 101 }, (_, index) => index === 0
      ? { id: "n-a", timestamp: null, importance: "mystery", title: 42, subject: long, description: long }
      : { id: `n-${index}`, timestamp: "2026-08-18T00:00:00+00:00", importance: "ERROR", title: "title", subject: "", description: "desc" })
    const read = vi.fn(async () => ({ notifications: { list } }))
    await expect(createUnraidReadTools({ read } as any).getNotifications()).resolves.toMatchObject({ ok: true, data: { unacknowledged: { length: 100 }, truncated: true } })
    expect(read).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("query SanctuaryNotifications"), {})
  })

  it("falls back to vars version and degrades malformed system fields", async () => {
    const read = vi.fn(async () => ({ vars: { id: LIVE_SERVER_ID, name: 42, version: "7.2.3" }, info: { os: { uptime: "123" }, versions: { core: { api: null } } }, array: { state: "x".repeat(200) } }))
    await expect(createUnraidReadTools({ read } as any).getSystem()).resolves.toMatchObject({ ok: true, data: { serverName: "", unraidVersion: "7.2.3", apiVersion: "", uptimeSeconds: 123, degraded: true } })
    expect(read).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("query SanctuarySystem"), {})
  })

  it("returns typed failures from every read tool", async () => {
    const failure = new Error("offline")
    for (const method of ["getStorage", "getDisks", "getNotifications", "getSystem"] as const) {
      const tools = createUnraidReadTools({ read: vi.fn(async () => { throw failure }) } as any)
      await expect(tools[method]()).resolves.toMatchObject({ ok: false, error: { code: "invalid_response", message: "offline" } })
    }
  })

  it("covers invalid timestamps, disk tie-breaking, and every notification sort predicate", async () => {
    const read = vi.fn()
      .mockResolvedValueOnce({
        disks: [
          { id: "Disk:b", name: "same", smartStatus: "PASSED", temperature: 1 },
          { id: "Disk:a", name: "same", smartStatus: "PASSED", temperature: 1 },
        ],
        array: { parityCheckStatus: { status: "running", date: "not-a-dateZ", errors: 0 } },
      })
      .mockResolvedValueOnce({ notifications: { list: [
        { id: "z", timestamp: null, importance: null, title: "z", subject: "", description: "" },
        { id: "b", timestamp: null, importance: "INFO", title: "b", subject: "", description: "" },
        { id: "a", timestamp: null, importance: "INFO", title: "a", subject: "", description: "" },
        { id: "old", timestamp: "2026-08-17T00:00:00Z", importance: "INFO", title: "old", subject: "", description: "" },
        { id: "new", timestamp: "2026-08-18T00:00:00Z", importance: "INFO", title: "new", subject: "", description: "" },
      ] } })
    const tools = createUnraidReadTools({ read } as any)
    await expect(tools.getDisks()).resolves.toMatchObject({ ok: true, data: { disks: [{ id: "Disk:a" }, { id: "Disk:b" }], parity: { completedAt: null, result: "in_progress" } } })
    await expect(tools.getNotifications()).resolves.toMatchObject({ ok: true, data: { unacknowledged: [
      { id: "new" }, { id: "old" }, { id: "a" }, { id: "b" }, { id: "z", severity: "unknown" },
    ] } })

    const datedBeforeUndated = createUnraidReadTools({ read: vi.fn(async () => ({ notifications: { list: [
      { id: "dated", timestamp: "2026-08-18T00:00:00Z", importance: "INFO", title: "dated", subject: "", description: "" },
      { id: "undated", timestamp: null, importance: "INFO", title: "undated", subject: "", description: "" },
    ] } })) } as any)
    await expect(datedBeforeUndated.getNotifications()).resolves.toMatchObject({ ok: true, data: { unacknowledged: [{ id: "dated" }, { id: "undated" }] } })
  })

  it("normalizes thrown non-client errors and primitive errors", async () => {
    await expect(createUnraidReadTools({ read: vi.fn(async () => { throw new Error("boom") }) } as any).listContainers()).resolves.toMatchObject({ ok: false, error: { code: "invalid_response", message: "boom" } })
    await expect(createUnraidReadTools({ read: vi.fn(async () => { throw 42 }) } as any).listContainers()).resolves.toMatchObject({ ok: false, error: { code: "invalid_response", message: "42" } })
  })

  it("wires every tool definition to the exact runtime method and fails closed without runtime", async () => {
    const sanctuary = {
      listContainers: vi.fn(async () => ({ ok: true, data: "containers" })),
      getContainerLogs: vi.fn(async (args) => ({ ok: true, data: args })),
      getStorage: vi.fn(async () => ({ ok: true, data: "storage" })),
      getDisks: vi.fn(async () => ({ ok: true, data: "disks" })),
      getNotifications: vi.fn(async () => ({ ok: true, data: "notifications" })),
      getSystem: vi.fn(async () => ({ ok: true, data: "system" })),
      getInstallState: vi.fn(async () => ({ ok: true, data: installData() })),
      checkServices: vi.fn(async () => ({ ok: true, data: "services" })),
      getDownloadQueue: vi.fn(async () => ({ ok: true, data: "download-queue" })),
      getMediaOptimization: vi.fn(async () => ({ ok: true, data: "media-optimization" })),
      searchMediaCatalog: vi.fn(async (args) => ({ ok: true, data: args })),
      resumeDownloadQueue: vi.fn(async () => ({ ok: true, data: "resumed" })),
      restartContainer: vi.fn(async (args) => ({ ok: true, data: args })),
    }
    for (const definition of unraidToolDefinitions) {
      const missing = JSON.parse(await definition.handler({}, undefined as any))
      expect(missing).toMatchObject({ ok: false, error: { code: "tool_context_missing" } })
      const args = definition.tool.function.name === "unraid_get_container_logs" ? { container: "alpha", tailLines: 7 }
        : definition.tool.function.name === "sanctuary_search_media_catalog" ? { query: "moon", limit: 3 }
        : definition.tool.function.name === "unraid_restart_container" ? { container: "alpha" } : {}
      expect(JSON.parse(await definition.handler(args, { sanctuary } as any)).ok).toBe(true)
    }
    expect(sanctuary.getContainerLogs).toHaveBeenCalledExactlyOnceWith({ container: "alpha", tailLines: 7 })
    expect(sanctuary.checkServices).toHaveBeenCalledExactlyOnceWith()
    expect(sanctuary.getInstallState).toHaveBeenCalledExactlyOnceWith()
    expect(sanctuary.getDownloadQueue).toHaveBeenCalledExactlyOnceWith()
    expect(sanctuary.getMediaOptimization).toHaveBeenCalledExactlyOnceWith()
    expect(sanctuary.searchMediaCatalog).toHaveBeenCalledExactlyOnceWith({ query: "moon", limit: 3 })
    const catalogDefinition = unraidToolDefinitions.find((definition) => definition.tool.function.name === "sanctuary_search_media_catalog")!
    expect(JSON.parse(await catalogDefinition.handler({ query: 7, limit: "3" }, { sanctuary } as any))).toMatchObject({ ok: true })
    expect(sanctuary.searchMediaCatalog).toHaveBeenLastCalledWith({})
    expect(sanctuary.resumeDownloadQueue).toHaveBeenCalledExactlyOnceWith()
    expect(sanctuary.restartContainer).toHaveBeenCalledExactlyOnceWith({ container: "alpha" }, undefined)
    const restartDefinition = unraidToolDefinitions.find((definition) => definition.tool.function.name === "unraid_restart_container")!
    expect(restartDefinition.approvalPolicy?.({}, {} as any)).toEqual({ kind: "required", policyId: "sanctuary.unraid.restart.v1", actionClass: "unraid.container.restart", requiresSoleCall: true })
    const resumeDefinition = unraidToolDefinitions.find((definition) => definition.tool.function.name === "sanctuary_resume_download_queue")!
    expect(resumeDefinition.approvalPolicy?.({}, {} as any)).toEqual({ kind: "required", policyId: "sanctuary.downloads.resume.v1", actionClass: "sanctuary.downloads.resume", requiresSoleCall: true })
    expect(resumeDefinition.riskProfile).toMatchObject({ mutates: "external_side_effect", risk: "high" })
  })

  it("never reaches the Sanctuary restart from an await turn without a relationship grant", async () => {
    const restartContainer = vi.fn()
    const context = { signin: vi.fn(), autonomousTurnKind: "await", agentRoot: "/tmp/none", sanctuary: { restartContainer } } as any
    const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
    const result = await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
    expect(restartContainer).not.toHaveBeenCalled()
    expect(JSON.parse(result)).toMatchObject({ ok: false })
  })

  it("returns every bounded install inspection state exactly and preserves the outer missing-runtime shape", async () => {
    const mismatchCodes = ["managed_file_missing", "managed_file_content", "managed_file_mode", "bundle_meta_missing", "bundle_meta_field", "bundle_meta_mode"]
    const states = [
      { ok: true, data: installData() },
      { ok: true, data: installData({ journalState: "rollback" }) },
      { ok: true, data: installData({ journalState: "committing", ready: false, repair: { actor: "human-required", action: "run_verified_update_recovery" } }) },
      { ok: true, data: installData({ liveBundleVersion: "0.1.0-alpha.797", parity: "mismatch", mismatchCodes, ready: false, repair: { actor: "human-required", action: "restart_from_verified_release" } }) },
      { ok: true, data: installData({ liveBundleVersion: "0.1.0-alpha.797", parity: "mismatch", mismatchCodes, journalState: "rollback", ready: false, repair: { actor: "human-required", action: "run_verified_update_recovery" } }) },
      { ok: true, data: installData({ liveBundleVersion: "0.1.0-alpha.797", parity: "mismatch", mismatchCodes, journalState: "committing", ready: false, repair: { actor: "human-required", action: "run_verified_update_recovery" } }) },
      ...["invalid_package_root", "invalid_package_source", "packaged_policy_not_empty", "package_version_mismatch"].map((code) => ({ ok: false, error: { code, message: "verified release contents are invalid", degraded: true, repair: { actor: "human-required", action: "roll_back_or_install_verified_release" } } })),
      ...["invalid_live_root", "invalid_live_bundle"].map((code) => ({ ok: false, error: { code, message: "installed Sanctuary bundle is invalid", degraded: true, repair: { actor: "human-required", action: "roll_back_or_install_verified_release" } } })),
      { ok: false, error: { code: "invalid_journal", message: "Sanctuary update recovery is required", degraded: true, repair: { actor: "human-required", action: "run_verified_update_recovery" } } },
      { ok: false, error: { code: "inspection_unavailable", message: "Sanctuary install state is unavailable", degraded: true, repair: { actor: "human-required", action: "run_verified_update_recovery" } } },
    ]
    const definition = unraidToolDefinitions.find((entry) => entry.tool.function.name === "sanctuary_get_install_state")!

    expect(definition.tool.function.parameters).toEqual({ type: "object", properties: {}, additionalProperties: false })
    expect(definition.tool.function.description).toBe("Check whether this Butler installation matches its verified release and report any repair needed.")
    expect(definition.riskProfile).toEqual({ mutates: "none", risk: "low" })
    for (const state of states) {
      const getInstallState = vi.fn(async () => structuredClone(state))
      await expect(definition.handler({}, { sanctuary: { getInstallState } } as any)).resolves.toBe(JSON.stringify(state))
      expect(getInstallState).toHaveBeenCalledExactlyOnceWith()
      expect(JSON.stringify(state)).not.toMatch(/(?:\/opt\/|\/home\/|sha256:|credential|stack)/u)
    }
    await expect(definition.handler({}, undefined as any)).resolves.toBe(JSON.stringify({ ok: false, error: { code: "tool_context_missing", message: "Sanctuary tools are not wired into this turn; this is a harness wiring gap, not a runtime outage — do not restart; report it. (code: tool-context-missing)", degraded: true } }))
  })

  describe("A-006 current requester routing", () => {
    const now = "2026-09-08T00:00:00.000Z"
    const temporaryRoots: string[] = []
    const policyTemplates = new Map<Policy, string>()
    type Kind = "owner" | "household_request" | "owner_event"
    type Policy = "valid" | "missing-grant" | "off" | "observed" | "installed" | "on-demand" | "missing-state"

    function ensurePolicyTemplate(policy: Policy): string {
      const existing = policyTemplates.get(policy)
      if (existing) return existing
      const templateRoot = root()
      try {
        let version = 0
        if (policy !== "missing-state") {
          version = updateStewardPolicy(templateRoot, {
            expectedVersion: version, actor: policyOwner("evt-desired"), now,
            mutation: { kind: "set_desired_state", key: "container:jellyfin", value: policy === "off" ? "off" : policy === "on-demand" ? "on_demand" : "on", provenance: policy === "observed" ? "observed" : "stated", source: "current owner statement" },
          }).version
        }
        if (policy !== "missing-grant") updateStewardPolicy(templateRoot, {
          expectedVersion: version, actor: policyOwner("evt-grant"), now,
          mutation: { kind: "grant_routine_action", key: "unraid.restart:jellyfin", action: "unraid.container.restart", targets: ["jellyfin"], maxCount: 2, windowMs: 1_800_000, verificationRequired: true, exclusions: [], provenance: policy === "installed" ? "installed_explicit_policy" : "stated" },
        })
        const policyFile = path.join(templateRoot, "state", "policy", "steward.json")
        for (const suffix of [".turn.lock", ".turn.lock-journal", ".turn.lock-wal", ".turn.lock-shm"]) {
          fs.rmSync(`${policyFile}${suffix}`, { force: true })
        }
        policyTemplates.set(policy, templateRoot)
        return templateRoot
      } catch (error) {
        fs.rmSync(templateRoot, { recursive: true, force: true })
        throw error
      }
    }

    beforeEach(() => {
      vi.useFakeTimers({ toFake: ["Date"] })
      vi.setSystemTime(new Date(now))
    })
    afterEach(() => {
      vi.useRealTimers()
      for (const directory of temporaryRoots.splice(0)) fs.rmSync(directory, { recursive: true, force: true })
    })
    afterAll(() => {
      for (const directory of policyTemplates.values()) fs.rmSync(directory, { recursive: true, force: true })
      policyTemplates.clear()
    })

    function fixture(kind: Kind, policy: Policy = "valid") {
      const agentRoot = root()
      temporaryRoots.push(agentRoot)
      const templateRoot = ensurePolicyTemplate(policy)
      fs.cpSync(templateRoot, agentRoot, { recursive: true })
      const policyDir = path.join(agentRoot, "state", "policy")
      if (fs.existsSync(policyDir)) fs.chmodSync(policyDir, 0o700)
      const friendId = kind === "household_request" ? "brother" : "ari"
      const profileId = kind === "owner" ? "sanctuary-owner" : kind === "household_request" ? "sanctuary-household" : "sanctuary-event"
      const profileVersion = kind === "owner" ? 7 : kind === "household_request" ? 5 : 4
      const authorization = { allowed: true as const, receiptId: "live-request-authorization", profileVersion, friendId, profileId }
      const authorizeTool = vi.fn(async (_name: string, _args: Record<string, string>) => authorization)
      const relationship = {
        profileId, ...(kind !== "owner_event" ? { requestId: "request-current" } : {}),
        actor: kind === "owner_event" ? undefined : { friendId, trustLevel: kind === "owner" ? "family" as const : "friend" as const, sessionEventId: "evt-current" },
        authorizedContextScopes: ["household.status"], advertisedToolNames: ["unraid_restart_container"], authorizeTool,
      }
      const containers = [{ id: "Docker:jellyfin", name: "jellyfin", state: "exited", degraded: false }]
      const listContainers = vi.fn(async (): Promise<unknown> => ({ ok: true, data: { containers, truncated: false } }))
      const restartContainer = vi.fn<NonNullable<ToolContext["sanctuary"]>["restartContainer"]>(async (_args, execution) => {
        if (execution?.routine) {
          const result = await execution.routine.reauthorize()
          if (!result.allowed) return { ok: false, error: { code: "stale_target", message: result.reason } }
        }
        return { ok: true, data: { container: "jellyfin", state: "running" } }
      })
      const unused = vi.fn(async () => { throw new Error("unexpected Sanctuary read") })
      const context: ToolContext = {
        signin: async () => undefined, agentName: "sanctuary", agentRoot, relationshipAuthorization: relationship,
        ...(kind !== "owner_event" ? { currentSession: { friendId, channel: "telegram", key: `telegram_${friendId}` } } : {}),
        sanctuary: {
          listContainers, restartContainer, getContainerLogs: unused, getStorage: unused, getDisks: unused, getNotifications: unused,
          getSystem: unused, getInstallState: unused, checkServices: unused, getDownloadQueue: unused, getMediaOptimization: unused, searchMediaCatalog: unused, resumeDownloadQueue: unused,
        },
      }
      if (kind === "owner_event") {
        const observed = recordExternalEvent({ agent: "sanctuary", source: "sanctuary-health", eventType: "health.observed", eventId: "container:Docker:jellyfin:availability", observationRevision: "current-observation", summary: "jellyfin is exited", evidence: ["jellyfin is exited"] }, { root: path.join(agentRoot, "events"), dispatchEnabled: true, now: () => now })
        const claimed = claimExternalEvent(observed.recordPath, { expectedGeneration: observed.generation, expectedVersion: observed.version, owner: "worker-current", now: () => now })
        Object.defineProperty(context, "currentExternalEvent", { configurable: true, enumerable: true, value: { schemaVersion: 1, recordPath: claimed.recordPath, agent: claimed.agent, source: claimed.source, eventId: claimed.eventId, generation: claimed.generation, observationRevision: claimed.observationRevision, claimOwner: claimed.claimOwner } })
      }
      return { agentRoot, context, relationship, authorization, authorizeTool, restartContainer, listContainers, containers }
    }

    for (const kind of ["owner", "household_request", "owner_event"] as const) {
      it(`${kind} carries the exact live policy and requester binding into dispatch`, async () => {
        const { context, relationship, authorization, restartContainer, listContainers } = fixture(kind)
        const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
        expect(classification).toMatchObject({
          policy: { kind: "not_required" },
          routineActionSelection: { kind: "standing", key: "unraid.restart:jellyfin", target: "jellyfin", expectedPolicyVersion: 2, expectedDesiredStateVersion: 1, expectedGrantVersion: 2, authorizationVersion: authorization.profileVersion, requester: { kind, friendId: authorization.friendId, profileId: relationship.profileId } },
        })
        if (kind === "owner_event") expect(classification.routineActionSelection).toHaveProperty("requester.event", context.currentExternalEvent)
        else expect(classification.routineActionSelection).toHaveProperty("requester.origin", context.currentSession)
        const result = JSON.parse(await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection }))
        expect(result).toMatchObject({ ok: true })
        expect(restartContainer).toHaveBeenCalledOnce()
        if (kind === "owner_event") expect(listContainers).toHaveBeenCalledOnce()
        else expect(listContainers).not.toHaveBeenCalled()
      })

      it.each(["missing-grant", "off", "observed", "installed", "on-demand", "missing-state"] as const)(`${kind} denies %s without turning denial into an approval`, async (policy) => {
        const { agentRoot, context, restartContainer } = fixture(kind, policy)
        const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
        if (kind === "owner" && policy === "missing-grant") {
          expect(classification).toEqual({ policy: { kind: "required", policyId: "sanctuary.unraid.restart.v1", actionClass: "unraid.container.restart", requiresSoleCall: true } })
          return
        }
        if (kind !== "owner_event" && policy === "on-demand") {
          expect(classification.routineActionSelection).toMatchObject({ kind: "standing" })
          return
        }
        expect(classification).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied", reason: expect.any(String) } })
        const result = JSON.parse(await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection }))
        expect(result).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
        expect(restartContainer).not.toHaveBeenCalled()
        expect(fs.existsSync(path.join(agentRoot, "state", "approvals"))).toBe(false)
      })
    }

    it.each(["request", "profile", "event", "session", "friend", "key", "cli", "inner"] as const)("rejects a non-current human %s binding even with a family actor", async (missing) => {
      const { context, relationship, restartContainer } = fixture("owner")
      if (missing === "request") relationship.requestId = ""
      if (missing === "profile") relationship.profileId = "unscoped-family"
      if (missing === "event") relationship.actor!.sessionEventId = ""
      if (missing === "session") context.currentSession = undefined
      if (missing === "friend") context.currentSession!.friendId = "someone-else"
      if (missing === "key") context.currentSession!.key = ""
      if (missing === "cli" || missing === "inner") context.currentSession!.channel = missing
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
      expect(classification).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
      await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it.each(["request", "profile", "friend", "event", "key", "channel", "relationship", "root", "arguments"] as const)("rejects %s drift while live authorization is awaited", async (drift) => {
      const { context, relationship, authorization, authorizeTool, restartContainer } = fixture("owner")
      const args = { container: "jellyfin" }
      authorizeTool.mockImplementationOnce(async () => {
        if (drift === "request") relationship.requestId = "request-changed"
        if (drift === "profile") relationship.profileId = "sanctuary-household"
        if (drift === "friend") relationship.actor!.friendId = "someone-else"
        if (drift === "event") relationship.actor!.sessionEventId = "evt-changed"
        if (drift === "key") context.currentSession!.key = "telegram_changed"
        if (drift === "channel") context.currentSession!.channel = "inner"
        if (drift === "relationship") context.relationshipAuthorization = { ...relationship }
        if (drift === "root") context.agentRoot = path.join(context.agentRoot!, "different")
        if (drift === "arguments") args.container = "other"
        return authorization
      })
      const classification = await classifyApprovalForInvocation("unraid_restart_container", args, context)
      expect(classification).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it.each(["friendId", "profileId", "requestId"] as const)("rejects a live authorization result for a different %s", async (field) => {
      const { context, authorization, authorizeTool } = fixture("owner")
      const changed = { ...authorization, [field]: "different-binding" }
      authorizeTool.mockResolvedValueOnce(changed)
      expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context))
        .toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    })

    it.each([
      undefined,
      null,
      { allowed: false, reason: "relationship revoked" },
      { allowed: true, receiptId: "unversioned" },
      { allowed: true, receiptId: "bad-version", profileVersion: 0 },
      { allowed: true, receiptId: "", profileVersion: 7 },
    ])("makes invalid live authorization %j non-approvable", async (response) => {
      const { context, authorizeTool } = fixture("owner")
      authorizeTool.mockResolvedValueOnce(response === undefined ? undefined : JSON.parse(JSON.stringify(response)))
      expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context))
        .toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    })

    it("keeps a relationship dependency failure non-approvable", async () => {
      const { context, authorizeTool } = fixture("owner")
      authorizeTool.mockRejectedValueOnce(new Error("relationship store unavailable"))
      expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context))
        .toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    })

    it.each(["generation", "observationRevision", "claimOwner", "claimExpiresAt", "executionState", "eventId"] as const)("rejects a changed event %s at the selection boundary", async (field) => {
      const { context, restartContainer } = fixture("owner_event")
      const event = context.currentExternalEvent!
      const record = readExternalEventRecord(event.recordPath)
      fs.writeFileSync(event.recordPath, JSON.stringify({ ...record, [field]: field === "generation" ? record.generation + 1 : field === "claimExpiresAt" ? now : field === "executionState" ? "handled" : "changed" }))
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
      expect(classification).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
      await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it.each(["running", "restarting", "unknown", "duplicate", "replaced"] as const)("rejects an event whose exact target is %s", async (state) => {
      const { context, containers, restartContainer } = fixture("owner_event")
      if (state === "duplicate") containers.push({ ...containers[0]! })
      else if (state === "replaced") containers[0]!.id = "Docker:replacement"
      else containers[0]!.state = state
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
      expect(classification).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
      await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it("dispatches a captured denial without reauthorization, approval, or adapter work", async () => {
      const { context, authorization, authorizeTool, restartContainer } = fixture("household_request", "off")
      authorizeTool.mockResolvedValueOnce(authorization).mockRejectedValue(new Error("must not reauthorize a denial"))
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
      const result = await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
      expect(JSON.parse(result)).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
      expect(authorizeTool).toHaveBeenCalledOnce()
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it("keeps one tool's captured denial from refusing a tool that takes no standing grant", async () => {
      const { context, relationship, listContainers } = fixture("owner")
      const relationshipAuthorization = { ...relationship, advertisedToolNames: ["unraid_list_containers"] }
      await execTool("unraid_list_containers", {}, { ...context, relationshipAuthorization, routineActionSelection: { kind: "denied", reason: "restart refused" } })
      expect(listContainers).toHaveBeenCalledOnce()
    })

    it("rejects a selection moved to another agent root even when policy and requester values match", async () => {
      const original = fixture("owner")
      const other = fixture("owner")
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, original.context)
      const result = await execTool("unraid_restart_container", { container: "jellyfin" }, { ...original.context, agentRoot: other.agentRoot, routineActionSelection: classification.routineActionSelection })
      expect(JSON.parse(result)).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
      expect(original.restartContainer).not.toHaveBeenCalled()
      expect(other.restartContainer).not.toHaveBeenCalled()
    })

    it.each(["owner", "household_request", "owner_event"] as const)("does not let %s discard the denial carrier and dispatch directly", async (kind) => {
      const { context, restartContainer } = fixture(kind, "off")
      expect(await approvalPolicyForInvocation("unraid_restart_container", { container: "jellyfin" }, context)).toEqual({ kind: "not_required" })
      const result = await execTool("unraid_restart_container", { container: "jellyfin" }, context)
      expect(JSON.parse(result)).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it.each(["request", "session", "friend"] as const)("keeps household repair tracking on the selected request despite %s drift", async (field) => {
      const { context, relationship, agentRoot } = fixture("household_request")
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
      const origin = { ...context.currentSession! }
      if (field === "request") relationship.requestId = "request-other"
      if (field === "session") context.currentSession!.key = "telegram_other"
      if (field === "friend") {
        relationship.actor!.friendId = "other-friend"
        context.currentSession!.friendId = "other-friend"
      }
      const result = await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
      expect(JSON.parse(result)).toMatchObject({ ok: false, error: { code: "stale_target" } })
      expect(readObligations(agentRoot)).toEqual([expect.objectContaining({ requestId: "request-current", origin, owedTo: origin, status: "investigating" })])
    })

    it.each(["owner", "household_request", "owner_event"] as const)("rejects the %s profile changing after selection", async (kind) => {
      const { context, authorization } = fixture(kind)
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
      authorization.profileVersion += 1
      const result = await execTool("unraid_restart_container", { container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
      expect(JSON.parse(result)).toMatchObject({ ok: false, error: { message: expect.stringContaining("profile version changed") } })
    })

    it("binds an approval only to the owner's own request, never to a household member's or an event's", async () => {
      const { ownerApproval } = unraidToolDefinitions.find((definition) => definition.tool.function.name === "unraid_restart_container")!
      const args = { container: "jellyfin" }
      const owner = fixture("owner")
      const bound = await ownerApproval!.authorize(args, owner.context)
      expect(bound).toEqual({ allowed: true, binding: { friendId: "ari", requestId: "request-current", sessionEventId: "evt-current", sessionKey: "telegram_ari", profileVersion: 7 } })
      if (!bound.allowed) throw new Error("the owner's request must bind")
      await expect(ownerApproval!.authorize(args, owner.context, bound.binding)).resolves.toEqual(bound)
      await expect(ownerApproval!.authorize(args, owner.context, { ...bound.binding, requestId: "request-other" })).resolves.toMatchObject({ allowed: false })
      for (const kind of ["household_request", "owner_event"] as const) {
        await expect(ownerApproval!.authorize(args, fixture(kind).context)).resolves.toEqual({ allowed: false, reason: "only the owner's own request can be approved" })
      }
    })

    it.each(["session", "relationship"] as const)("rejects %s binding drift between the real authorization return and its consumer", async (field) => {
      const { context } = fixture("owner")
      const authorize = relationshipAuthorizationOwner.authorizeRoutineActionRequester
      vi.spyOn(relationshipAuthorizationOwner, "authorizeRoutineActionRequester").mockImplementationOnce(async (...input) => {
        const result = await authorize(...input)
        if (field === "session") context.currentSession!.key = "telegram_changed_after_authorization"
        else context.relationshipAuthorization = undefined
        return result
      })
      expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context))
        .toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied", reason: expect.stringContaining("after authorization") } })
    })

    it("preserves a captured denial at the direct handler boundary without authorization or runtime work", async () => {
      const { context, authorizeTool, restartContainer } = fixture("household_request", "off")
      const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)
      const restart = unraidToolDefinitions.find((definition) => definition.tool.function.name === "unraid_restart_container")!
      const result = await restart.handler({ container: "jellyfin" }, { ...context, routineActionSelection: classification.routineActionSelection })
      expect(JSON.parse(String(result))).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
      expect(authorizeTool).toHaveBeenCalledOnce()
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it("rejects an event that lost its relationship and selection instead of treating it as legacy approval", async () => {
      const { context, restartContainer } = fixture("owner_event")
      context.relationshipAuthorization = undefined
      const result = await execTool("unraid_restart_container", { container: "jellyfin" }, context)
      expect(JSON.parse(result)).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
      expect(restartContainer).not.toHaveBeenCalled()
    })

    it.each(["runtime", "profile", "friend"] as const)("rejects an event with missing current %s authority", async (field) => {
      const { context, authorization, authorizeTool } = fixture("owner_event")
      if (field === "runtime") context.sanctuary = undefined
      if (field === "profile") {
        const { profileId: _profileId, ...unbound } = authorization
        authorizeTool.mockResolvedValueOnce(JSON.parse(JSON.stringify(unbound)))
      }
      if (field === "friend") authorization.friendId = ""
      expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context))
        .toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied", reason: expect.stringContaining("health event authorization is unavailable") } })
    })

    it.each(["unavailable", null, { ok: false }, { ok: true, data: null }, { ok: true, data: { containers: [], truncated: true } }, { ok: true, data: { containers: null, truncated: false } }])("rejects unavailable or incomplete event inventory %j", async (inventory) => {
      const { context, listContainers } = fixture("owner_event")
      if (inventory === "unavailable") listContainers.mockRejectedValueOnce(new Error("inventory unavailable"))
      else listContainers.mockResolvedValueOnce(inventory)
      expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context))
        .toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied", reason: expect.stringContaining("container status") } })
    })

    it.each(["kind", "target"] as const)("rejects an event reauthorization with a different expected requester %s", async (field) => {
      const { context, authorization } = fixture("owner_event")
      const selection = (await classifyApprovalForInvocation("unraid_restart_container", { container: "jellyfin" }, context)).routineActionSelection
      if (selection?.kind !== "standing" || selection.requester.kind !== "owner_event") throw new Error("fixture requires a standing event selection")
      const requester = field === "kind" ? currentOwnerRequester : { ...selection.requester, target: { ...selection.requester.target, name: "other" } }
      expect(await relationshipAuthorizationOwner.authorizeRoutineActionRequester(context, { container: "jellyfin" }, { requester, profileVersion: authorization.profileVersion }))
        .toEqual({ allowed: false, reason: "current health event target binding changed" })
    })
  })

  it("uses standing policy only for an exact family-authorized routine restart and otherwise preserves approval", async () => {
    const agentRoot = root()
    updateStewardPolicy(agentRoot, {
      expectedVersion: 0,
      actor: policyOwner("evt-1"),
      mutation: { kind: "grant_routine_action", key: "unraid.restart:alpha", action: "unraid.container.restart", targets: ["alpha"], maxCount: 2, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" },
    })
    const expectedPolicyVersion = expectContainerOn(agentRoot, "alpha")
    const restart = unraidToolDefinitions.find((definition) => definition.tool.function.name === "unraid_restart_container")!
    const restartContainer = vi.fn(async (_args, execution) => {
      expect(await execution.routine.reauthorize()).toEqual({ allowed: true, receiptId: "relationship-1", profileVersion: 7 })
      return { ok: true }
    })
    const context = { ...ownerContext(agentRoot), sanctuary: { restartContainer } } as any
    expect(await approvalPolicyForInvocation("unraid_restart_container", { container: "alpha" }, context)).toEqual({ kind: "not_required" })
    const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, context)
    await execTool("unraid_restart_container", { container: "alpha" }, { ...context, routineActionSelection: classification.routineActionSelection })
    expect(context.sanctuary.restartContainer).toHaveBeenCalledWith({ container: "alpha" }, { routine: expect.objectContaining({ key: "unraid.restart:alpha", expectedPolicyVersion, expectedDesiredStateVersion: 2, expectedGrantVersion: 1, requester: currentOwnerRequester, reauthorize: expect.any(Function) }) })
    expect(await approvalPolicyForInvocation("unraid_restart_container", { container: "other" }, context)).toMatchObject({ kind: "required" })
    expect(await classifyApprovalForInvocation("unraid_restart_container", { container: 7 }, context)).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    const beforePolicyId = (await approvalPolicyForInvocation("unraid_restart_container", { container: "other" }, context) as { policyId: string }).policyId
    updateStewardPolicy(agentRoot, { expectedVersion: expectedPolicyVersion, actor: policyOwner("evt-4"), mutation: { kind: "set_desired_state", key: "container:other", value: "on", provenance: "stated", source: "request" } })
    const afterPolicyId = (await approvalPolicyForInvocation("unraid_restart_container", { container: "other" }, context) as { policyId: string }).policyId
    expect(afterPolicyId).toBe(beforePolicyId)
    const nonFamily = { ...context, relationshipAuthorization: { ...context.relationshipAuthorization, actor: { friendId: "brother", trustLevel: "friend", sessionEventId: "evt-3" } } }
    expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, nonFamily)).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    const missingVersion = { ...context, relationshipAuthorization: { ...context.relationshipAuthorization, authorizeTool: () => ({ allowed: true as const, receiptId: "relationship-unversioned" }) } }
    expect(await classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, missingVersion)).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    const selection = classification.routineActionSelection!
    expect(JSON.parse(await restart.handler({ container: "alpha" }, { ...context, agentRoot: undefined, routineActionSelection: selection }))).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
    expect(JSON.parse(await restart.handler({ container: "alpha" }, { ...context, relationshipAuthorization: nonFamily.relationshipAuthorization, routineActionSelection: selection }))).toMatchObject({ ok: false, error: { code: "routine_action_denied" } })
    expect(JSON.parse(await restart.handler({ container: "other" }, { ...context, routineActionSelection: { ...selection, expectedPolicyVersion: expectedPolicyVersion + 1 } }))).toMatchObject({ ok: false, error: { message: expect.stringContaining("arguments changed") } })
    expect(JSON.parse(await restart.handler({ container: "alpha" }, { ...context, routineActionSelection: selection }))).toMatchObject({ ok: false, error: { message: expect.stringContaining("version changed") } })
  })

  it("lets a household request trigger the Butler's standing restart grant and tracks the exact return obligation", async () => {
    const agentRoot = root()
    updateStewardPolicy(agentRoot, {
      expectedVersion: 0,
      actor: policyOwner("evt-owner-grant"),
      mutation: { kind: "grant_routine_action", key: "unraid.restart:books", action: "unraid.container.restart", targets: ["books"], maxCount: 2, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" },
    })
    const expectedPolicyVersion = expectContainerOn(agentRoot, "books")
    const restartContainer = vi.fn(async () => ({ ok: true, data: { container: "books", state: "running" } }))
    const authorizeTool = vi.fn(async () => ({ allowed: true as const, receiptId: "household-request-authorization", profileVersion: 1 }))
    const context = {
      signin: async () => undefined,
      agentName: "butler",
      agentRoot,
      currentSession: { friendId: "brother", channel: "telegram", key: "telegram:777:888", sessionPath: path.join(agentRoot, "session.json") },
      relationshipAuthorization: {
        profileId: "sanctuary-household",
        requestId: "telegram-request-1",
        authorizedContextScopes: ["own_requests"],
        advertisedToolNames: ["unraid_restart_container"],
        actor: { friendId: "brother", trustLevel: "friend" as const, sessionEventId: "evt-household-request" },
        authorizeTool,
      },
      sanctuary: { restartContainer },
    } as any

    const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "books" }, context)
    expect(classification).toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "standing", key: "unraid.restart:books", target: "books", expectedPolicyVersion } })
    const result = JSON.parse(await execTool("unraid_restart_container", { container: "books" }, { ...context, routineActionSelection: classification.routineActionSelection }))
    expect(result).toMatchObject({ ok: true })
    expect(restartContainer).toHaveBeenCalledOnce()
    expect(authorizeTool).toHaveBeenCalledWith("unraid_restart_container", { container: "books" })
    expect(readObligations(agentRoot)).toContainEqual(expect.objectContaining({
      origin: { friendId: "brother", channel: "telegram", key: "telegram:777:888" },
      owedTo: { friendId: "brother", channel: "telegram", key: "telegram:777:888" },
      requestId: "telegram-request-1",
      status: "updating_runtime",
      nextAction: "Report the verified outcome to the exact requester",
      returnReadyAt: expect.any(String),
      returnEvidenceRef: "unraid-restart:books:verified",
      content: expect.stringContaining("books"),
    }))

    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "music" }, context))
      .resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    const mismatchedRequester = { ...context, currentSession: { ...context.currentSession, friendId: "someone-else" } }
    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "books" }, mismatchedRequester))
      .resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    expect(restartContainer).toHaveBeenCalledOnce()
  })

  it.each(["reported failure", "thrown failure"] as const)("keeps the household return obligation visible after a %s", async (failure) => {
    const agentRoot = root()
    updateStewardPolicy(agentRoot, { expectedVersion: 0, actor: policyOwner("evt-owner-grant"),
      mutation: { kind: "grant_routine_action", key: "unraid.restart:books", action: "unraid.container.restart", targets: ["books"], maxCount: 2, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" } })
    expectContainerOn(agentRoot, "books")
    const restartContainer = failure === "reported failure"
      ? vi.fn(async () => ({ ok: false, error: { message: "still down" } }))
      : vi.fn(async () => { throw new Error("restart transport failed") })
    const context = { signin: async () => undefined, agentName: "butler", agentRoot,
      currentSession: { friendId: "brother", channel: "telegram", key: "telegram:777:888", sessionPath: path.join(agentRoot, "session.json") },
      relationshipAuthorization: { profileId: "sanctuary-household", requestId: `request-${failure}`, authorizedContextScopes: ["own_requests"], advertisedToolNames: ["unraid_restart_container"],
        actor: { friendId: "brother", trustLevel: "friend" as const, sessionEventId: "evt-request" }, authorizeTool: async () => ({ allowed: true as const, receiptId: "request-auth", profileVersion: 1 }) },
      sanctuary: { restartContainer } } as any
    const classification = await classifyApprovalForInvocation("unraid_restart_container", { container: "books" }, context)
    const execution = execTool("unraid_restart_container", { container: "books" }, { ...context, routineActionSelection: classification.routineActionSelection })
    if (failure === "thrown failure") await expect(execution).rejects.toThrow("restart transport failed")
    else await expect(execution).resolves.toContain('"ok":false')
    const obligation = readObligations(agentRoot).find((candidate) => candidate.requestId === `request-${failure}`)!
    expect(obligation).toEqual(expect.objectContaining({ status: "investigating", nextAction: expect.stringContaining("report back") }))
    expect(obligation).not.toHaveProperty("returnReadyAt")
  })

  it("reuses the exact pending household return obligation and fails closed when its store is unavailable", async () => {
    const restart = unraidToolDefinitions.find((definition) => definition.tool.function.name === "unraid_restart_container")!
    const agentRoot = root()
    updateStewardPolicy(agentRoot, { expectedVersion: 0, actor: policyOwner("evt-owner-grant"), mutation: { kind: "grant_routine_action", key: "unraid.restart:books", action: "unraid.container.restart", targets: ["books"], maxCount: 2, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" } })
    expectContainerOn(agentRoot, "books")
    const restartContainer = vi.fn(async () => ({ ok: true }))
    const relationshipAuthorization = {
      profileId: "sanctuary-household",
      requestId: "request-repeat",
      authorizedContextScopes: ["own_requests"], advertisedToolNames: ["unraid_restart_container"],
      actor: { friendId: "brother", trustLevel: "friend" as const, sessionEventId: "evt-repeat" },
      authorizeTool: vi.fn(async () => ({ allowed: true as const, receiptId: "repeat-authorization", profileVersion: 1 })),
    }
    const currentSession = { friendId: "brother", channel: "telegram", key: "telegram:777:888" }
    const context = { agentRoot, currentSession, relationshipAuthorization, sanctuary: { restartContainer } } as any
    context.routineActionSelection = (await classifyApprovalForInvocation("unraid_restart_container", { container: "books" }, context)).routineActionSelection

    await expect(restart.handler({ container: "books" }, context)).resolves.toContain('"ok":true')
    await expect(restart.handler({ container: "books" }, context)).resolves.toContain('"ok":true')
    expect(readObligations(agentRoot)).toHaveLength(1)

    await expect(restart.handler({ container: "books" }, { ...context, agentRoot: undefined }))
      .resolves.toContain("routine action authorization is unavailable")
    expect(restartContainer).toHaveBeenCalledTimes(2)
  })

  it("preserves the original thrown restart error when no household obligation exists", async () => {
    const restart = unraidToolDefinitions.find((definition) => definition.tool.function.name === "unraid_restart_container")!
    const agentRoot = root()
    updateStewardPolicy(agentRoot, { expectedVersion: 0, actor: policyOwner("evt-owner-grant"), mutation: { kind: "grant_routine_action", key: "unraid.restart:books", action: "unraid.container.restart", targets: ["books"], maxCount: 2, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" } })
    expectContainerOn(agentRoot, "books")
    const context = {
      ...ownerContext(agentRoot),
      sanctuary: { restartContainer: async () => { throw new Error("restart transport failed") } },
    } as any
    context.routineActionSelection = (await classifyApprovalForInvocation("unraid_restart_container", { container: "books" }, context)).routineActionSelection
    await expect(restart.handler({ container: "books" }, context)).rejects.toThrow("restart transport failed")
  })

  it("denies without approval when relationship authority disappears", async () => {
    const agentRoot = root()
    let reads = 0
    const context = ownerContext(agentRoot)
    const relationshipAuthorization = context.relationshipAuthorization
    Object.defineProperty(context, "relationshipAuthorization", {
      configurable: true,
      get: () => { reads += 1; return reads === 1 ? relationshipAuthorization : undefined },
    })

    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "books" }, context))
      .resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
  })

  it("keeps invalid relationship authority and malformed policy non-approvable", async () => {
    const agentRoot = root()
    updateStewardPolicy(agentRoot, {
      expectedVersion: 0,
      actor: policyOwner("evt-1"),
      mutation: { kind: "grant_routine_action", key: "unraid.restart:alpha", action: "unraid.container.restart", targets: ["alpha"], maxCount: 2, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" },
    })
    expectContainerOn(agentRoot, "alpha")
    const authorizeTool = vi.fn<NonNullable<ToolContext["relationshipAuthorization"]>["authorizeTool"]>(async () => ({ allowed: false as const, reason: "relationship revoked" }))
    const context = ownerContext(agentRoot)
    context.relationshipAuthorization.authorizeTool = authorizeTool

    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, context)).resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })
    expect(authorizeTool).toHaveBeenCalledWith("unraid_restart_container", { container: "alpha" })

    authorizeTool.mockResolvedValueOnce({ allowed: true as const, receiptId: "unversioned" })
    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, context)).resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })

    authorizeTool.mockRejectedValueOnce(new Error("relationship store offline"))
    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, context)).resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied" } })

    fs.writeFileSync(path.join(agentRoot, "state", "policy", "steward.json"), "{\"broken\":true}\n")
    authorizeTool.mockResolvedValueOnce({ allowed: true, receiptId: "current", profileVersion: 7 })
    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, context)).resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied", reason: expect.stringContaining("invalid") } })
  })

  it("denies without approval or mutation while the exact action and target remain unresolved", async () => {
    const agentRoot = root()
    updateStewardPolicy(agentRoot, {
      expectedVersion: 0,
      actor: policyOwner("evt-1"),
      mutation: { kind: "grant_routine_action", key: "unraid.restart:alpha", action: "unraid.container.restart", targets: ["alpha"], maxCount: 4, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" },
    })
    const expectedPolicyVersion = expectContainerOn(agentRoot, "alpha")
    const receipt = consumeRoutineActionGrant(agentRoot, { key: "unraid.restart:alpha", action: "unraid.container.restart", target: "alpha", expectedPolicyVersion, requester: currentOwnerRequester, authorizationReceiptId: "relationship-1", authorizationVersion: 7 })
    transitionRoutineActionReceipt(agentRoot, { id: receipt.id, expectedState: "reserved", state: "attempting" })
    transitionRoutineActionReceipt(agentRoot, { id: receipt.id, expectedState: "attempting", state: "recovery_pending", effectReceipt: "ack", recoveryState: { state: "pending", compensation: "none" } })
    const restartContainer = vi.fn()
    const context = {
      ...ownerContext(agentRoot),
      sanctuary: { restartContainer },
    } as any
    context.relationshipAuthorization.authorizeTool = async () => ({ allowed: true as const, receiptId: "relationship-2", profileVersion: 8 })

    await expect(classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, context)).resolves.toMatchObject({ policy: { kind: "not_required" }, routineActionSelection: { kind: "denied", reason: expect.stringContaining("unresolved") } })
    expect(restartContainer).not.toHaveBeenCalled()
  })

  it.each([
    [{ allowed: false as const, reason: "revoked" }, "revoked"],
    [{ allowed: true as const, receiptId: "unversioned" }, "not versioned"],
  ])("passes central relationship denial through the narrow post-resolution routine callback", async (authorization, reason) => {
    const agentRoot = root()
    updateStewardPolicy(agentRoot, { expectedVersion: 0, actor: policyOwner("evt-1"), mutation: { kind: "grant_routine_action", key: "unraid.restart:alpha", action: "unraid.container.restart", targets: ["alpha"], maxCount: 2, windowMs: 3_600_000, verificationRequired: true, exclusions: [], provenance: "stated" } })
    expectContainerOn(agentRoot, "alpha")
    const restart = unraidToolDefinitions.find((definition) => definition.tool.function.name === "unraid_restart_container")!
    const context = {
      ...ownerContext(agentRoot),
      sanctuary: { restartContainer: async (_args: unknown, execution: any) => execution.routine.reauthorize() },
    } as any
    context.routineActionSelection = (await classifyApprovalForInvocation("unraid_restart_container", { container: "alpha" }, context)).routineActionSelection
    context.relationshipAuthorization.authorizeTool = async () => authorization

    await expect(restart.handler({ container: "alpha" }, context)).resolves.toContain(reason)
  })
})
