import { afterEach, describe, it, expect, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"

vi.mock("../../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn(),
}))

const mockRuntimeConfigs = vi.hoisted(() => new Map<string, any>())
const mockMachineRuntimeConfigs = vi.hoisted(() => new Map<string, any>())
vi.mock("../../../heart/runtime-credentials", () => ({
  refreshRuntimeCredentialConfig: vi.fn(async (agentName: string) => mockRuntimeConfigs.get(agentName) ?? {
    ok: false,
    reason: "missing",
    itemPath: `vault:${agentName}:runtime/config`,
    error: `no runtime credentials stored at vault:${agentName}:runtime/config`,
  }),
  refreshMachineRuntimeCredentialConfig: vi.fn(async (agentName: string, machineId: string) => mockMachineRuntimeConfigs.get(agentName) ?? {
    ok: false,
    reason: "missing",
    itemPath: `vault:${agentName}:runtime/machines/${machineId}/config`,
    error: `no machine runtime credentials stored at vault:${agentName}:runtime/machines/${machineId}/config`,
  }),
}))

vi.mock("../../../heart/machine-identity", () => ({
  loadOrCreateMachineIdentity: vi.fn(() => ({ machineId: "machine_test" })),
}))

import type { DoctorDeps, DoctorResult } from "../../../heart/daemon/doctor-types"
import {
  runDoctorChecks,
  checkDaemon,
  checkCliPath,
  checkGit,
  checkAgents,
  checkSenses,
  daemonAccount,
  accountUid,
  checkHabits,
  checkSecurity,
  checkTrips,
  checkMailroom,
  checkFriends,
  checkDisk,
  checkMemory,
  checkLifecycle,
} from "../../../heart/daemon/doctor"
import { refreshRuntimeCredentialConfig } from "../../../heart/runtime-credentials"
import { buildBlueBubblesWebhookCallbackUrl } from "../../../senses/bluebubbles/webhook-registration"

// The server-account check has its own tests (host-account-verifier.test.ts);
// here every server runs under the agent's declared host account unless a test says otherwise.
const hostAccount = vi.hoisted(() => ({ verify: vi.fn(async (_input: unknown) => undefined) }))
vi.mock("../../../senses/bluebubbles/host-account-verifier", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../senses/bluebubbles/host-account-verifier")>()),
  verifyBlueBubblesServerAccount: (input: unknown) => hostAccount.verify(input),
}))

function createMockDeps(overrides: Partial<DoctorDeps> = {}): DoctorDeps {
  return {
    existsSync: vi.fn().mockReturnValue(false),
    readFileSync: vi.fn().mockReturnValue("{}"),
    readdirSync: vi.fn().mockReturnValue([]),
    statSync: vi.fn().mockReturnValue({ mode: 0o600, size: 100, mtimeMs: Date.now() }),
    checkSocketAlive: vi.fn().mockResolvedValue(false),
    socketPath: "/tmp/test.sock",
    bundlesRoot: "/tmp/bundles",
    homedir: "/tmp/home",
    envPath: "/tmp/home/.ouro-cli/bin:/usr/bin",
    platform: "darwin",
    ...overrides,
  }
}

// ── Helper: build an existsSync that returns true only for specified paths ──
function existsFor(paths: string[]): (p: string) => boolean {
  const set = new Set(paths)
  return (p: string) => {
    if (set.has(p)) return true
    if (!p.endsWith(".ouro/agent.json")) return false
    const bundleRoot = p.slice(0, -"/agent.json".length)
    return paths.some((candidate) => candidate.startsWith(`${bundleRoot}/`))
  }
}

// ── Helper: build a readdirSync that returns entries for specified dirs ──
function readdirFor(map: Record<string, string[]>): (p: string) => string[] {
  return (p: string) => map[p] ?? []
}

// ── Helper: build a readFileSync that returns content for specified paths ──
function readFileFor(map: Record<string, string>): (p: string) => string {
  return (p: string) => {
    if (p in map) return map[p]
    throw new Error(`ENOENT: ${p}`)
  }
}

// ── Helper: build a statSync that returns stats for specified paths ──
function statFor(
  map: Record<string, { mode: number; size: number; mtimeMs?: number }>,
): (p: string) => { mode: number; size: number; mtimeMs: number } {
  return (p: string) => {
    if (p in map) return { mtimeMs: Date.now(), ...map[p] }
    throw new Error(`ENOENT: ${p}`)
  }
}

function seedRuntimeConfig(agentName: string, config: Record<string, unknown>): void {
  mockRuntimeConfigs.set(agentName, {
    ok: true,
    itemPath: `vault:${agentName}:runtime/config`,
    config,
    revision: "runtime_test",
    updatedAt: "2026-04-14T00:00:00.000Z",
  })
  mockMachineRuntimeConfigs.set(agentName, {
    ok: true,
    itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
    config,
    revision: "runtime_machine_test",
    updatedAt: "2026-04-14T00:00:00.000Z",
  })
}

afterEach(() => {
  mockRuntimeConfigs.clear()
  mockMachineRuntimeConfigs.clear()
})

describe("runDoctorChecks", () => {
  it("returns a DoctorResult with categories and summary", async () => {
    const deps = createMockDeps()
    const result: DoctorResult = await runDoctorChecks(deps)

    expect(result).toHaveProperty("categories")
    expect(result).toHaveProperty("summary")
    expect(Array.isArray(result.categories)).toBe(true)
    expect(result.categories.length).toBeGreaterThan(0)
    expect(typeof result.summary.passed).toBe("number")
    expect(typeof result.summary.warnings).toBe("number")
    expect(typeof result.summary.failed).toBe("number")
  })

  it("returns all 7 expected category names", async () => {
    const deps = createMockDeps()
    const result = await runDoctorChecks(deps)
    const names = result.categories.map((c) => c.name)

    expect(names).toContain("CLI")
    expect(names).toContain("Daemon")
    expect(names).toContain("Agents")
    expect(names).toContain("Senses")
    expect(names).toContain("Habits")
    expect(names).toContain("Security")
    expect(names).toContain("Disk")
    expect(names).toContain("Git")
  })

  it("summary counts match the total checks across categories", async () => {
    const deps = createMockDeps()
    const result = await runDoctorChecks(deps)

    const totalChecks = result.categories.reduce(
      (sum, cat) => sum + cat.checks.length,
      0,
    )
    const summaryTotal =
      result.summary.passed + result.summary.warnings + result.summary.failed

    expect(summaryTotal).toBe(totalChecks)
  })

  it("individual check failures do not crash the overall run", async () => {
    const deps = createMockDeps({
      existsSync: vi.fn().mockImplementation(() => {
        throw new Error("simulated fs explosion")
      }),
    })

    const result = await runDoctorChecks(deps)
    expect(result.categories.length).toBeGreaterThan(0)
    expect(result.summary.failed).toBeGreaterThan(0)
  })

  it("handles non-Error throws in category checkers", async () => {
    const deps = createMockDeps({
      existsSync: vi.fn().mockImplementation(() => {
        throw "string error" // eslint-disable-line no-throw-literal
      }),
    })

    const result = await runDoctorChecks(deps)
    expect(result.categories.length).toBeGreaterThan(0)
    // The crash detail should stringify the non-Error value
    const failedChecks = result.categories.flatMap((c) => c.checks).filter((c) => c.status === "fail")
    expect(failedChecks.some((c) => c.detail?.includes("string error"))).toBe(true)
  })
})

// ── CLI PATH checks ──

describe("checkGit", () => {
  it("passes with the host's git, ignoring the portable git's directory", () => {
    const deps = createMockDeps({
      envPath: "/tmp/home/.ouro-cli/tools/git/bin::/usr/bin",
      existsSync: existsFor(["/tmp/home/.ouro-cli/tools/git/bin/git", "/usr/bin/git"]),
    })
    expect(checkGit(deps)).toEqual({ name: "Git", checks: [{ label: "git", status: "pass", detail: "system git: /usr/bin/git" }] })
  })

  it("passes with only the portable git", () => {
    const deps = createMockDeps({
      envPath: "/tmp/home/.ouro-cli/tools/git/bin:/usr/bin",
      existsSync: existsFor(["/tmp/home/.ouro-cli/tools/git/bin/git"]),
    })
    expect(checkGit(deps).checks[0]).toEqual({
      label: "git", status: "pass", detail: "portable git: /tmp/home/.ouro-cli/tools/git (this host has no git of its own)",
    })
  })

  it("fails when a syncing agent has no git, and names the fix for the platform", () => {
    const deps = createMockDeps({
      envPath: undefined,
      platform: "linux",
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/a.ouro/agent.json", "/tmp/bundles/b.ouro/agent.json", "/tmp/bundles/c.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["a.ouro", "b.ouro", "c.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/a.ouro/agent.json": JSON.stringify({ sync: { enabled: true } }),
        "/tmp/bundles/b.ouro/agent.json": JSON.stringify({ sync: { enabled: false } }),
        "/tmp/bundles/c.ouro/agent.json": "not json",
      }),
    })
    const fix = ["arm64", "x64", "arm"].includes(process.arch) ? "ouro git install" : "install git with the host's package manager"
    expect(checkGit(deps).checks[0]).toEqual({
      label: "git", status: "fail", detail: `no git on this host, and bundle sync needs it for a; fix: ${fix}`,
    })
  })

  it("warns when no agent syncs", () => {
    const deps = createMockDeps({ envPath: "/usr/bin", platform: "darwin" })
    expect(checkGit(deps).checks[0]).toEqual({
      label: "git", status: "warn", detail: "no git on this host; bundle sync and `ouro clone` need it; fix: install git with the host's package manager",
    })
  })
})

describe("checkCliPath", () => {
  it("passes when PATH resolves to the managed ouro wrapper", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/home/.ouro-cli/bin/ouro"]),
      readFileSync: readFileFor({
        "/tmp/home/.ouro-cli/bin/ouro": `#!/bin/sh
# Check for dev mode — if dev-config.json exists, dispatch to the dev repo
# Skip dev dispatch for "up" command (explicitly returns to production)
DEV_CONFIG="$HOME/.ouro-cli/dev-config.json"
if [ -f "$DEV_CONFIG" ] && [ "$1" != "up" ]; then
  DEV_REPO=$(node -e "try{console.log(JSON.parse(require('fs').readFileSync('$DEV_CONFIG','utf-8')).repoPath)}catch{}" 2>/dev/null)
  DEV_ENTRY="$DEV_REPO/dist/heart/daemon/ouro-entry.js"
  if [ -n "$DEV_REPO" ] && [ -e "$DEV_ENTRY" ]; then
    exec node "$DEV_ENTRY" "$@"
  fi
fi
# Fall back to installed version
ENTRY="$HOME/.ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js"
if [ ! -e "$ENTRY" ]; then
  echo "ouro not installed. Run: npx ouro.bot@latest" >&2
  exit 1
fi
exec node "$ENTRY" "$@"
`,
      }),
    })

    const cat = checkCliPath(deps)

    expect(cat.name).toBe("CLI")
    expect(cat.checks[0]).toMatchObject({
      label: "ouro PATH resolution",
      status: "pass",
    })
  })

  it("reports the unattended updater's last run, warning when it could not confirm an update", () => {
    const statePath = "/tmp/home/.ouro-cli/update-state.json"
    const state = (outcome: string, detail: string) => JSON.stringify({
      schemaVersion: 1, lastRunAt: new Date().toISOString(), outcome, currentVersion: "0.1.0-alpha.1836", latestVersion: "0.1.0-alpha.1836",
      detail, failedVersions: [], consecutiveFailures: 1,
    })
    const failed = checkCliPath(createMockDeps({ readFileSync: readFileFor({ [statePath]: state("unreachable", "npmjs: fetch failed; github: HTTP 403 from api.github.com") }) }))
    expect(failed.checks[1]).toMatchObject({ id: "cli.updates", label: "unattended updates", status: "warn" })
    expect(failed.checks[1].detail).toContain("needs attention: unreachable")
    expect(failed.checks[1].detail).toContain("github: HTTP 403 from api.github.com")

    const current = checkCliPath(createMockDeps({ readFileSync: readFileFor({ [statePath]: state("current", "current at 0.1.0-alpha.1836") }) }))
    expect(current.checks[1]).toMatchObject({ status: "pass", detail: expect.stringContaining("current at 0.1.0-alpha.1836") })

    const freshButStuck = JSON.stringify({
      schemaVersion: 1, outcome: "deferred", lastRunAt: new Date().toISOString(),
      deferredSince: new Date(Date.now() - 86_400_000).toISOString(), currentVersion: "0.1.0-alpha.1836",
      latestVersion: "0.1.0-alpha.1900", waitingInstalled: true, detail: "not enough memory",
    })
    const stuck = checkCliPath(createMockDeps({ readFileSync: readFileFor({ [statePath]: freshButStuck }) }))
    expect(stuck.checks[1]).toMatchObject({ id: "cli.updates", status: "warn", detail: expect.stringMatching(/needs attention.*not enough memory.*ouro update 0.1.0-alpha.1900/) })

    const held = checkCliPath(createMockDeps({
      readFileSync: readFileFor({ [statePath]: state("current", "current").replace(/"lastRunAt":"[^"]*"/, '"lastRunAt":"2020-01-01T00:00:00.000Z"') }),
      macUpdates: () => ({ by: "held", heldBy: "slugger" }),
    }))
    expect(held.checks[1]).toMatchObject({ status: "pass", detail: expect.stringContaining("off for slugger") })

    const none = checkCliPath(createMockDeps({ readFileSync: readFileFor({}) }))
    expect(none.checks[1]).toMatchObject({ status: "pass", detail: expect.stringContaining("no update check recorded yet") })
  })

  it("fails with exact remediation when PATH resolves to a stale external ouro first", () => {
    const deps = createMockDeps({
      envPath: "/opt/homebrew/bin:/tmp/home/.ouro-cli/bin:/usr/bin",
      existsSync: existsFor(["/opt/homebrew/bin/ouro", "/tmp/home/.ouro-cli/bin/ouro"]),
      readFileSync: readFileFor({
        "/opt/homebrew/bin/ouro": '#!/bin/sh\nexec npx --yes @ouro.bot/cli@0.1.0-alpha.323 "$@"\n',
        "/tmp/home/.ouro-cli/bin/ouro": "current",
      }),
    })

    const cat = checkCliPath(deps)

    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("PATH resolves ouro to /opt/homebrew/bin/ouro before /tmp/home/.ouro-cli/bin/ouro")
    expect(cat.checks[0].detail).toContain("move /tmp/home/.ouro-cli/bin before /opt/homebrew/bin in PATH")
    expect(cat.checks[0].detail).toContain("remove/replace /opt/homebrew/bin/ouro")
  })

  it("warns with exact remediation when ouro is not on PATH", () => {
    const deps = createMockDeps({
      envPath: "/usr/bin:/bin",
      existsSync: existsFor([]),
    })

    const cat = checkCliPath(deps)

    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("PATH does not resolve ouro")
    expect(cat.checks[0].detail).toContain("add /tmp/home/.ouro-cli/bin to PATH")
  })

  it("warns when envPath is omitted from doctor deps", () => {
    const deps = createMockDeps({
      envPath: undefined,
      existsSync: existsFor([]),
    })

    const cat = checkCliPath(deps)

    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("PATH does not resolve ouro")
  })
})

// ── Daemon checks ──

describe("checkDaemon", () => {
  it("passes when socket exists and responds", async () => {
    const deps = createMockDeps({
      existsSync: vi.fn().mockReturnValue(true),
      checkSocketAlive: vi.fn().mockResolvedValue(true),
    })
    const cat = await checkDaemon(deps)
    expect(cat.name).toBe("Daemon")
    expect(cat.checks).toHaveLength(2)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].label).toContain("socket exists")
    expect(cat.checks[1].status).toBe("pass")
    expect(cat.checks[1].label).toContain("responsive")
  })

  it("fails when socket is missing", async () => {
    const deps = createMockDeps({
      existsSync: vi.fn().mockReturnValue(false),
    })
    const cat = await checkDaemon(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[1].status).toBe("fail")
    expect(cat.checks[1].detail).toContain("socket missing")
  })

  it("fails when socket exists but unresponsive", async () => {
    const deps = createMockDeps({
      existsSync: vi.fn().mockReturnValue(true),
      checkSocketAlive: vi.fn().mockResolvedValue(false),
    })
    const cat = await checkDaemon(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[1].status).toBe("fail")
    expect(cat.checks[1].detail).toContain("unresponsive")
  })
})

// ── Agent checks ──

describe("checkAgents", () => {
  it("fails when bundles dir does not exist", () => {
    const deps = createMockDeps({
      existsSync: existsFor([]),
    })
    const cat = checkAgents(deps)
    expect(cat.name).toBe("Agents")
    expect(cat.checks).toHaveLength(1)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("not found")
  })

  it("warns when bundles dir is empty", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": [] }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no agent bundles")
  })

  it.each([["humanFacing", "agentFacing"], ["outward", "inner"]])("passes for agent with valid agent.json (%s, %s)", (outward, inner) => {
    const validConfig = JSON.stringify({
      version: 2,
      [outward]: { provider: "anthropic", model: "claude-4" },
      [inner]: { provider: "anthropic", model: "claude-4" },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": validConfig }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toBe("valid")
  })

  it("fails when agent.json lacks both lanes, with the commands that set them", () => {
    const incompleteConfig = JSON.stringify({ version: 2 })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": incompleteConfig }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toBe("missing fields: humanFacing, agentFacing; fix: ouro use --agent test --lane outward --provider <provider> --model <model> and ouro use --agent test --lane inner --provider <provider> --model <model>")
  })

  it("only warns about an old agent.json that the next load gives both lanes", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": JSON.stringify({ version: 1, provider: "anthropic" }) }),
    })
    expect(checkAgents(deps).checks[0]).toMatchObject({ status: "warn", detail: "missing fields: humanFacing, agentFacing" })
  })

  it("only warns when agent.json lacks a version", () => {
    const lane = { provider: "anthropic", model: "claude-4" }
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": JSON.stringify({ humanFacing: lane, agentFacing: lane }) }),
    })
    expect(checkAgents(deps).checks[0]).toMatchObject({ status: "warn", detail: "missing fields: version" })
  })

  it("fails when humanFacing has missing sub-fields", () => {
    const config = JSON.stringify({
      version: 2,
      humanFacing: { provider: "anthropic" },
      agentFacing: { provider: "anthropic", model: "claude-4" },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("humanFacing.model")
  })

  it("fails when agentFacing has missing sub-fields", () => {
    const config = JSON.stringify({
      version: 2,
      humanFacing: { provider: "anthropic", model: "claude-4" },
      agentFacing: {},
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("agentFacing.provider")
  })

  it("fails when agent.json is unparseable", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": "NOT JSON{{{" }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("unparseable")
  })

  it("keeps a present but unreadable agent.json diagnosable", () => {
    const configPath = "/tmp/bundles/test.ouro/agent.json"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", configPath]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: (target) => {
        if (target === configPath) throw new Error("EACCES")
        return "{}"
      },
    })

    expect(checkAgents(deps).checks).toEqual([expect.objectContaining({
      label: "test.ouro/agent.json",
      status: "fail",
      detail: "unparseable JSON",
    })])
  })

  it("ignores task-only .ouro directories without agent.json", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks).toEqual([{
      label: "agent bundles",
      status: "warn",
      detail: "no agent bundles found",
    }])
  })

  it("fails when humanFacing.provider is missing but model is present", () => {
    const config = JSON.stringify({
      version: 2,
      humanFacing: { model: "claude-4" },
      agentFacing: { provider: "anthropic", model: "claude-4" },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("humanFacing.provider")
    expect(cat.checks[0].detail).not.toContain("humanFacing.model")
  })

  it("warns when version field is missing but facings are present", () => {
    const config = JSON.stringify({
      humanFacing: { provider: "anthropic", model: "claude-4" },
      agentFacing: { provider: "anthropic", model: "claude-4" },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("version")
  })

  it("skips agent.json that does not exist during senses check", async () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["noconfig.ouro"] }),
    })
    const cat = await checkSenses(deps)
    // Should produce a fallback warning since no senses were found
    expect(cat.checks[0].status).toBe("warn")
  })

  it("keeps a valid agent and ignores a second task-only directory", () => {
    const validConfig = JSON.stringify({
      version: 2,
      humanFacing: { provider: "anthropic", model: "claude-4" },
      agentFacing: { provider: "anthropic", model: "claude-4" },
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/good.ouro/agent.json",
        // bad.ouro/agent.json does NOT exist
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["good.ouro", "bad.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/good.ouro/agent.json": validConfig }),
    })
    const cat = checkAgents(deps)
    expect(cat.checks).toHaveLength(1)
    expect(cat.checks[0].status).toBe("pass")
  })
})

// ── Senses checks ──

describe("checkSenses", () => {
  const hostDeps = () => createMockDeps({
    existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
    readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": JSON.stringify({ senses: { bluebubbles: { enabled: true, hostUsername: "slugger" } } }) }),
  })

  it("skips a discovered agent whose config disappears before inspection", async () => {
    let configChecks = 0
    const deps = createMockDeps({
      existsSync: (target) => {
        if (target === "/tmp/bundles") return true
        if (target === "/tmp/bundles/test.ouro/agent.json") {
          configChecks += 1
          return configChecks === 1
        }
        return false
      },
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toEqual([{ label: "senses", status: "warn", detail: "no agents with senses config found" }])
  })

  it("leaves BlueBubbles to ouro-v2 for an agent it runs, instead of suggesting a command that refuses", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "doctor-v2-"))
    fs.mkdirSync(path.join(bundlesRoot, "test.ouro"))
    fs.writeFileSync(path.join(bundlesRoot, "test.ouro", "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
    seedRuntimeConfig("test", { bluebubbles: { serverUrl: "http://example.com", password: "pw" } })
    const configPath = `${bundlesRoot}/test.ouro/agent.json`

    const cat = await checkSenses(createMockDeps({
      bundlesRoot,
      existsSync: existsFor([bundlesRoot, configPath]),
      readdirSync: readdirFor({ [bundlesRoot]: ["test.ouro"] }),
      readFileSync: readFileFor({ [configPath]: JSON.stringify({ senses: { bluebubbles: { enabled: true } } }) }),
    }))

    expect(cat.checks.map(({ detail }) => detail)).toEqual(["enabled", `not checked here, because ouro-v2 runs it; run: ouro-v2 doctor --bundle '${bundlesRoot}/test.ouro'`])
    fs.rmSync(bundlesRoot, { recursive: true })
  })

  it("passes for well-formed senses config", async () => {
    const config = JSON.stringify({
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: "clawdbot" },
      },
    })
    seedRuntimeConfig("test", {
      bluebubbles: { serverUrl: "http://bluebubbles.local", password: "pw" },
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
    })
    const cat = await checkSenses({ ...deps, checkSocketAlive: async () => true, daemonAccount: () => ({ running: true, user: "ari", uid: 501 }), accountUid: () => 502 })
    expect(cat.name).toBe("Senses")
    expect(cat.checks).toHaveLength(7)
    expect(cat.checks.slice(0, 4).every((c) => c.status === "pass")).toBe(true)
    expect(cat.checks[0].detail).toBe("enabled")
    expect(cat.checks[1].detail).toBe("disabled")
    expect(cat.checks[3]).toEqual(expect.objectContaining({
      label: "test.ouro bluebubbles config",
      detail: "http://bluebubbles.local (host account clawdbot)",
    }))
    // Configuration being well-formed says nothing about delivery: this bundle
    // has never recorded an inbound message, and that must not read as healthy.
    expect(cat.checks[4]).toEqual(expect.objectContaining({ label: "test.ouro bluebubbles server address", status: "warn", detail: expect.stringMatching(/^plain http to an address outside this Mac and the tailnet.*`ouro connect bluebubbles --agent test`$/) }))
    expect(cat.checks[5]).toEqual({
      label: "test.ouro bluebubbles iMessage host",
      status: "warn",
      detail: "the daemon runs as ari, not clawdbot, the account declared for the agent's own Apple ID, so a shell on ari could send iMessages from whatever Apple ID that account's Messages uses, perhaps the person's. Each letter answer is marked shared-apple-id until a human runs the daemon under clawdbot.",
    })
    expect(cat.checks[6]).toEqual(expect.objectContaining({
      id: "senses.bluebubbles.inbound_liveness",
      label: "test.ouro bluebubbles inbound delivery",
      status: "warn",
    }))
  })

  it.each([
    ["http://127.0.0.1:1234", "on this Mac: the server password stays on this machine, and the mailbox reads letter answers from it"],
    ["https://bb.example.com", "over https: the server password is encrypted in transit, and the mailbox reads letter answers from it"],
    ["http://100.100.1.2:1234", "at a tailnet address: Tailscale's tunnel encrypts the server password in transit while it is up, and the mailbox reads letter answers from it"],
  ])("passes the BlueBubbles address %s, and says why (2026-11-26)", async (serverUrl, detail) => {
    seedRuntimeConfig("test", { bluebubbles: { serverUrl, password: "pw" } })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": JSON.stringify({ senses: { bluebubbles: { enabled: true, hostUsername: "slugger" } } }) }),
    })
    const checks = (await checkSenses({ ...deps, checkSocketAlive: async () => true, daemonAccount: () => ({ running: true, user: "slugger", uid: 502 }), accountUid: () => 502 })).checks
    expect(checks.find((c) => c.label === "test.ouro bluebubbles server address")).toEqual({ label: "test.ouro bluebubbles server address", status: "pass", detail })
    expect(checks.find((c) => c.label === "test.ouro bluebubbles iMessage host")).toEqual({
      label: "test.ouro bluebubbles iMessage host", status: "pass",
      detail: "the daemon runs as slugger, the account declared as signed in to the agent's own Apple ID, so a shell beside it can send as the agent, not from the person's Messages.",
    })
  })

  it("warns about an address that isn't an http or https URL, and names the fix", async () => {
    for (const serverUrl of ["bluebubbles.local:1234", "ws://127.0.0.1:1234"]) {
      seedRuntimeConfig("test", { bluebubbles: { serverUrl, password: "pw" } })
      const checks = (await checkSenses({ ...hostDeps(), daemonAccount: () => ({ running: true, user: "slugger", uid: 502 }) })).checks
      expect(checks.find((c) => c.label === "test.ouro bluebubbles server address")).toEqual({
        label: "test.ouro bluebubbles server address", status: "warn",
        detail: `${serverUrl} isn't an http or https URL, so the mailbox won't read letter answers from it. Correct it, then re-attach with \`ouro connect bluebubbles --agent test\``,
      })
    }
  })

  it("compares the daemon's account with the host account by uid, so it holds when ouro doctor runs as the person", async () => {
    seedRuntimeConfig("test", { bluebubbles: { serverUrl: "http://127.0.0.1:1234", password: "pw" } })
    const host = async (extra: Partial<DoctorDeps>) => (await checkSenses({ ...hostDeps(), socketPath: "/nonexistent/ouro-doctor-test.sock", checkSocketAlive: async () => true, ...extra })).checks.find((c) => c.label === "test.ouro bluebubbles iMessage host")!
    // ouro doctor runs as ari; the daemon's socket belongs to uid 502, which is slugger's.
    expect(await host({ daemonAccount: () => ({ running: true, user: null, uid: 502 }), accountUid: (name) => (name === "slugger" ? 502 : null) })).toEqual({
      label: "test.ouro bluebubbles iMessage host", status: "pass",
      detail: "the daemon runs as slugger, the account declared as signed in to the agent's own Apple ID, so a shell beside it can send as the agent, not from the person's Messages.",
    })
    expect(await host({ daemonAccount: () => ({ running: true, user: null, uid: 503 }), accountUid: () => 502 })).toEqual({
      label: "test.ouro bluebubbles iMessage host", status: "warn",
      detail: "the daemon runs as uid 503, not slugger, the account declared for the agent's own Apple ID, so a shell on uid 503 could send iMessages from whatever Apple ID that account's Messages uses, perhaps the person's. Each letter answer is marked shared-apple-id until a human runs the daemon under slugger.",
    })
    expect((await host({ daemonAccount: () => ({ running: true, user: "ari", uid: 501 }), accountUid: () => null })).detail)
      .toMatch(/^the daemon runs as ari, not slugger \(no macOS account slugger exists on this Mac\), the account declared/)
    // A socket no daemon answers on was left by one that died.
    expect((await host({ daemonAccount: () => ({ running: true, user: null, uid: 502 }), accountUid: () => 502, checkSocketAlive: async () => false })).detail)
      .toMatch(/The daemon isn't running, so this judges the account ouro doctor runs as\.$/)
    // By default the socket's owner names the daemon's account; this socket path holds no daemon.
    expect((await host({ accountUid: () => 502 })).detail).toMatch(/The daemon isn't running, so this judges the account ouro doctor runs as\.$/)
    const socketPath = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "doctor-socket-")), "daemon.sock")
    fs.writeFileSync(socketPath, "")
    const own = await host({ socketPath, accountUid: () => null })
    expect(own.detail).toContain(`the daemon runs as ${os.userInfo().username}, not slugger`)
    expect(own.detail).not.toContain("isn't running")
    expect(daemonAccount(socketPath, { uid: fs.statSync(socketPath).uid + 1, username: "someone" })).toEqual({ running: true, user: null, uid: fs.statSync(socketPath).uid })
  })

  it("reads an account's uid with id, and has none for an account that doesn't exist", () => {
    expect(accountUid(os.userInfo().username)).toBe(os.userInfo().uid)
    expect(accountUid("no-such-account-ouro-doctor")).toBeNull()
    expect(accountUid("x", (() => "not a number\n") as never)).toBeNull()
  })

  it("fails the BlueBubbles host account check when no host account is declared", async () => {
    const config = JSON.stringify({ senses: { bluebubbles: { enabled: true } } })
    seedRuntimeConfig("test", {
      bluebubbles: { serverUrl: "http://bluebubbles.local", password: "pw" },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = await checkSenses(deps)
    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles host account",
      status: "fail",
      detail: expect.stringContaining("no host account declared (senses.bluebubbles.hostUsername)"),
    }))
    expect(cat.checks.some((c) => c.label === "test.ouro bluebubbles config")).toBe(false)
  })

  it("warns when senses config is missing", async () => {
    const config = JSON.stringify({ version: 2 })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = await checkSenses(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no senses config")
  })

  it("fails when sense entry is malformed (not an object)", async () => {
    const config = JSON.stringify({
      senses: { cli: "not-an-object" },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = await checkSenses(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("malformed")
  })

  it("warns when sense entry is missing enabled boolean", async () => {
    const config = JSON.stringify({
      senses: { cli: { port: 3000 } },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = await checkSenses(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("missing enabled")
  })

  it("warns when no agents have senses config", async () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": [] }),
    })
    const cat = await checkSenses(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no agents")
  })

  it("fails enabled Mail config checks when hosted Blob reader fields are missing", async () => {
    const config = JSON.stringify({
      senses: {
        mail: { enabled: true },
      },
    })
    seedRuntimeConfig("test", {
      workSubstrate: { mode: "hosted" },
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: {},
      },
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro mail config",
      status: "fail",
      detail: "missing mailroom.privateKeys/mailroom.azureAccountUrl for hosted Blob reader",
    }))
  })

  it("fails enabled Mail config checks when mailbox identity is missing", async () => {
    const config = JSON.stringify({
      senses: {
        mail: { enabled: true },
      },
    })
    seedRuntimeConfig("test", {
      mailroom: {
        privateKeys: { mail_slugger: "PRIVATE KEY" },
      },
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro mail config",
      status: "fail",
      detail: "missing mailroom.mailboxAddress",
    }))
  })

  it("passes enabled Mail config checks and reports hosted Blob plus autonomy kill switch state", async () => {
    const config = JSON.stringify({
      senses: {
        mail: { enabled: true },
      },
    })
    seedRuntimeConfig("test", {
      workSubstrate: { mode: "hosted" },
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: { mail_slugger: "PRIVATE KEY" },
        azureAccountUrl: "https://mailstore.blob.core.windows.net",
        azureContainer: "mailroom",
        autonomousSendPolicy: {
          enabled: true,
          killSwitch: true,
        },
      },
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro mail config",
      status: "pass",
      detail: "slugger@ouro.bot; hosted azure-blob https://mailstore.blob.core.windows.net/mailroom; autonomy enabled; kill switch on",
    }))
  })

  // ── mail.key_coverage ───────────────────────────────────────────────────
  //
  // Doctor reads the verdict the mail sense already wrote, the same way the
  // bluebubbles inbound-delivery check reads sense state. It must not re-derive
  // coverage here: doctor makes no network calls and holds no registry, so the
  // sense's per-cycle record is the only honest source.
  function mailCoverageDeps(coverage: unknown, overrides: { stateExists?: boolean } = {}): DoctorDeps {
    const statePath = "/tmp/bundles/test.ouro/state/senses/mail/runtime.json"
    const stateExists = overrides.stateExists ?? true
    seedRuntimeConfig("test", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: { mail_slugger_native: "PRIVATE KEY" },
      },
    })
    return createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
        ...(stateExists ? [statePath] : []),
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": JSON.stringify({ senses: { mail: { enabled: true } } }),
        ...(stateExists ? { [statePath]: JSON.stringify({ schemaVersion: 1, keyCoverage: coverage }) } : {}),
      }),
    })
  }

  it("passes mail key coverage when the sense recorded every declared key as covered", async () => {
    const cat = await checkSenses(mailCoverageDeps({
      status: "covered",
      declaredKeyIds: ["mail_slugger_native", "mail_slugger-hey_4c628d031cbe560c"],
      absentKeyIds: [],
      reason: null,
      checkedAt: "2026-07-27T12:00:00.000Z",
    }))

    expect(cat.checks).toContainEqual(expect.objectContaining({
      id: "mail.key_coverage",
      label: "test.ouro mail key coverage",
      status: "pass",
    }))
  })

  it("fails mail key coverage and names the key the vault cannot decrypt with", async () => {
    const cat = await checkSenses(mailCoverageDeps({
      status: "absent",
      declaredKeyIds: ["mail_slugger_native", "mail_slugger-hey_6e7b4bfa34c0b826"],
      absentKeyIds: ["mail_slugger-hey_6e7b4bfa34c0b826"],
      reason: null,
      checkedAt: "2026-07-27T12:00:00.000Z",
    }))

    const check = cat.checks.find((entry) => entry.id === "mail.key_coverage")
    expect(check?.status).toBe("fail")
    expect(check?.detail).toContain("mail_slugger-hey_6e7b4bfa34c0b826")
  })

  it("warns rather than failing mail key coverage when the sense could not verify it", async () => {
    const cat = await checkSenses(mailCoverageDeps({
      status: "could-not-verify",
      declaredKeyIds: [],
      absentKeyIds: [],
      reason: "vault vault:slugger:runtime/config read is unavailable",
      checkedAt: "2026-07-27T12:00:00.000Z",
    }))

    const check = cat.checks.find((entry) => entry.id === "mail.key_coverage")
    expect(check?.status).toBe("warn")
    expect(check?.detail).toContain("read is unavailable")
  })

  it("warns when the mail sense has not written a coverage verdict yet", async () => {
    const cat = await checkSenses(mailCoverageDeps(undefined, { stateExists: false }))

    expect(cat.checks).toContainEqual(expect.objectContaining({
      id: "mail.key_coverage",
      status: "warn",
      detail: expect.stringContaining("no mail sense runtime state"),
    }))
  })

  it("warns when the mail sense runtime state is unparseable", async () => {
    const statePath = "/tmp/bundles/test.ouro/state/senses/mail/runtime.json"
    seedRuntimeConfig("test", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: { mail_slugger_native: "PRIVATE KEY" },
      },
    })
    const cat = await checkSenses(createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json", statePath]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": JSON.stringify({ senses: { mail: { enabled: true } } }),
        [statePath]: "{not-json",
      }),
    }))

    expect(cat.checks).toContainEqual(expect.objectContaining({
      id: "mail.key_coverage",
      status: "warn",
    }))
  })

  it("warns when the recorded coverage status is not one doctor knows", async () => {
    const cat = await checkSenses(mailCoverageDeps({ status: "gibberish" }))

    expect(cat.checks).toContainEqual(expect.objectContaining({
      id: "mail.key_coverage",
      status: "warn",
    }))
  })

  it("warns when runtime state predates the coverage record entirely", async () => {
    const statePath = "/tmp/bundles/test.ouro/state/senses/mail/runtime.json"
    seedRuntimeConfig("test", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: { mail_slugger_native: "PRIVATE KEY" },
      },
    })
    const cat = await checkSenses(createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json", statePath]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": JSON.stringify({ senses: { mail: { enabled: true } } }),
        [statePath]: JSON.stringify({ schemaVersion: 1, status: "running" }),
      }),
    }))

    expect(cat.checks).toContainEqual(expect.objectContaining({
      id: "mail.key_coverage",
      status: "warn",
      detail: expect.stringContaining("no reason recorded"),
    }))
  })

  it("reads a single covered key in the singular", async () => {
    const cat = await checkSenses(mailCoverageDeps({
      status: "covered",
      declaredKeyIds: ["mail_slugger_native"],
      absentKeyIds: [],
      reason: null,
      checkedAt: "2026-07-27T12:00:00.000Z",
    }))

    expect(cat.checks).toContainEqual(expect.objectContaining({
      id: "mail.key_coverage",
      status: "pass",
      detail: "the 1 registry-declared mail key has a private half in the vault (recorded 2026-07-27T12:00:00.000Z)",
    }))
  })

  it("names every absent key when more than one is missing", async () => {
    const cat = await checkSenses(mailCoverageDeps({
      status: "absent",
      declaredKeyIds: ["mail_slugger_native", "mail_slugger-hey_6e7b4bfa34c0b826"],
      absentKeyIds: ["mail_slugger_native", "mail_slugger-hey_6e7b4bfa34c0b826"],
      reason: null,
      checkedAt: "2026-07-27T12:00:00.000Z",
    }))

    const check = cat.checks.find((entry) => entry.id === "mail.key_coverage")
    expect(check?.status).toBe("fail")
    expect(check?.detail).toContain("declares mail keys with no private half")
    expect(check?.detail).toContain("mail_slugger_native, mail_slugger-hey_6e7b4bfa34c0b826")
  })

  it("passes enabled local Mail config checks and reports autonomy fallback state", async () => {
    const config = JSON.stringify({
      senses: {
        mail: { enabled: true },
      },
    })
    seedRuntimeConfig("test", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: { mail_slugger: "PRIVATE KEY" },
        storePath: "/tmp/bundles/test.ouro/state/mailroom",
      },
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro mail config",
      status: "pass",
      detail: "slugger@ouro.bot; local file Mailroom; autonomy disabled; kill switch off",
    }))
  })

  it("fails enabled Mail config checks when portable runtime config is unavailable", async () => {
    const config = JSON.stringify({
      senses: {
        mail: { enabled: true },
      },
    })
    mockRuntimeConfigs.set("test", {
      ok: false,
      reason: "locked",
      itemPath: "vault:test:runtime/config",
      error: "vault is locked",
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro mail config",
      status: "fail",
      detail: "runtime config unavailable: vault is locked",
    }))
  })

  it("fails when agent.json is unparseable for senses check", async () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": "BROKEN" }),
    })
    const cat = await checkSenses(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("unparseable")
  })

  it("handles null sense entry", async () => {
    const config = JSON.stringify({
      senses: { cli: null },
    })
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = await checkSenses(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("malformed")
  })

  it("actively probes enabled BlueBubbles upstreams and surfaces actionable failures", async () => {
    const config = JSON.stringify({
      senses: {
        bluebubbles: { enabled: true, hostUsername: "clawdbot" },
      },
    })
    seedRuntimeConfig("test", {
      bluebubbles: {
        serverUrl: "http://bluebubbles.local",
        password: "pw",
      },
      bluebubblesChannel: {
        requestTimeoutMs: 1234,
      },
    })
    const fetchImpl = vi.fn().mockRejectedValue(new Error("fetch failed"))
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
      fetchImpl,
    })

    const cat = await checkSenses(deps)

    expect(fetchImpl).toHaveBeenCalledWith(
      "http://bluebubbles.local/api/v1/message/count?password=pw",
      expect.objectContaining({
        method: "GET",
        signal: expect.any(AbortSignal),
      }),
    )
    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles upstream",
      status: "fail",
      detail: expect.stringContaining("Cannot reach BlueBubbles at http://bluebubbles.local"),
    }))
    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles upstream",
      detail: expect.stringContaining("Check `bluebubbles.serverUrl`"),
    }))
  })

  it("passes enabled BlueBubbles upstream checks when the server responds", async () => {
    const config = JSON.stringify({
      senses: {
        bluebubbles: { enabled: true, hostUsername: "clawdbot" },
      },
    })
    seedRuntimeConfig("test", {
      bluebubbles: {
        serverUrl: "http://bluebubbles.local",
        password: "pw",
      },
    })
    const fetchImpl = vi.fn().mockResolvedValue(new Response("{}", { status: 200 }))
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
      fetchImpl,
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles upstream",
      status: "pass",
      detail: "upstream reachable",
    }))
  })

  it("reports an exact owned BlueBubbles webhook without exposing its callback secret", async () => {
    const config = JSON.stringify({
      senses: {
        bluebubbles: { enabled: true, hostUsername: "clawdbot" },
      },
    })
    seedRuntimeConfig("test", {
      bluebubbles: {
        serverUrl: "http://bluebubbles.local",
        password: "doctor-secret",
      },
      bluebubblesChannel: {
        port: 19001,
        webhookPath: "/incoming-bluebubbles",
        requestTimeoutMs: 1234,
      },
    })
    const desired = buildBlueBubblesWebhookCallbackUrl({
      serverUrl: "http://bluebubbles.local",
      password: "doctor-secret",
      callbackPort: 19001,
      callbackPath: "/incoming-bluebubbles",
      agentName: "test",
      machineId: "machine_test",
      requestTimeoutMs: 1234,
      listenerReady: true,
    })
    const fetchImpl = vi.fn(async (url: string | URL | Request) => {
      const text = String(url)
      if (text.includes("/api/v1/message/count")) return new Response("{}", { status: 200 })
      return new Response(JSON.stringify({
        data: [{ id: 44, url: desired, events: ["*"] }],
      }), { status: 200 })
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
      fetchImpl: fetchImpl as unknown as typeof fetch,
    })

    const cat = await checkSenses(deps)

    expect(fetchImpl).toHaveBeenCalledWith(
      "http://bluebubbles.local/api/v1/webhook?password=doctor-secret",
      expect.objectContaining({ method: "GET", signal: expect.any(AbortSignal) }),
    )
    const webhook = cat.checks.find((check) => check.id === "senses.bluebubbles.webhook")
    expect(webhook).toEqual({
      id: "senses.bluebubbles.webhook",
      label: "test.ouro bluebubbles webhook",
      status: "pass",
      detail: "one exact Ouro-owned BlueBubbles webhook is registered",
    })
    expect(JSON.stringify(webhook)).not.toContain("doctor-secret")
    expect(JSON.stringify(webhook)).not.toContain("ouroWebhook=")
  })

  it("reports webhook drift separately from upstream reachability", async () => {
    const config = JSON.stringify({ senses: { bluebubbles: { enabled: true, hostUsername: "clawdbot" } } })
    seedRuntimeConfig("test", {
      bluebubbles: { serverUrl: "http://bluebubbles.local", password: "pw" },
      bluebubblesChannel: { port: 19001, webhookPath: "/incoming-bluebubbles" },
    })
    const fetchImpl = vi.fn(async (url: string | URL | Request) => String(url).includes("/api/v1/message/count")
      ? new Response("{}", { status: 200 })
      : new Response(JSON.stringify({ data: [] }), { status: 200 }))
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
      fetchImpl: fetchImpl as unknown as typeof fetch,
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual({
      id: "senses.bluebubbles.webhook",
      label: "test.ouro bluebubbles webhook",
      status: "fail",
      detail: "the Ouro-owned BlueBubbles webhook is missing",
    })
    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles upstream",
      status: "pass",
    }))
  })

  it("fails enabled BlueBubbles config checks before probing when secrets fields are missing", async () => {
    const config = JSON.stringify({
      senses: {
        bluebubbles: { enabled: true, hostUsername: "clawdbot" },
      },
    })
    seedRuntimeConfig("test", {
      bluebubbles: {
        serverUrl: "",
      },
    })
    const fetchImpl = vi.fn()
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
      fetchImpl,
    })

    const cat = await checkSenses(deps)

    expect(fetchImpl).not.toHaveBeenCalled()
    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles config",
      status: "fail",
      detail: "missing bluebubbles.serverUrl/bluebubbles.password",
    }))
  })

  it("treats missing enabled BlueBubbles machine config as not attached", async () => {
    const config = JSON.stringify({
      senses: {
        bluebubbles: { enabled: true, hostUsername: "clawdbot" },
      },
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
      fetchImpl: vi.fn(),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles config",
      status: "pass",
      detail: "not attached on this machine",
    }))
  })

  it("fails enabled BlueBubbles config checks when machine runtime config is invalid", async () => {
    const config = JSON.stringify({
      senses: {
        bluebubbles: { enabled: true, hostUsername: "clawdbot" },
      },
    })
    mockMachineRuntimeConfigs.set("test", {
      ok: false,
      reason: "invalid",
      itemPath: "vault:test:runtime/machines/machine_test/config",
      error: "runtime credential payload is malformed",
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
      }),
      fetchImpl: vi.fn(),
    })

    const cat = await checkSenses(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro bluebubbles config",
      status: "fail",
      detail: "machine runtime config unavailable: runtime credential payload is malformed",
    }))
  })
})

// ── Habits checks ──

describe("checkHabits", () => {
  it("passes when habits dir exists and plists present", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/habits",
        "/tmp/home/Library/LaunchAgents",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/habits": ["daily.md"],
        "/tmp/home/Library/LaunchAgents": ["bot.ouro.test.daily.plist"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/habits/daily.md": "---\ntitle: Daily\ncadence: 30m\nstatus: active\n---\n\nCheck in.\n",
      }),
    })
    const cat = checkHabits(deps)
    expect(cat.name).toBe("Habits")
    expect(cat.checks.some((c) => c.label.includes("habits dir") && c.status === "pass")).toBe(true)
    expect(cat.checks.some((c) => c.label.includes("launchd") && c.status === "pass")).toBe(true)
  })

  it("fails when habits dir exists but no plists found", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/habits",
        "/tmp/home/Library/LaunchAgents",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/habits": ["heartbeat.md"],
        "/tmp/home/Library/LaunchAgents": ["com.other.plist"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/habits/heartbeat.md": "---\ntitle: Heartbeat\ncadence: 30m\nstatus: active\n---\n\nCheck in.\n",
      }),
    })
    const cat = checkHabits(deps)
    expect(cat.checks.some((c) => c.label.includes("launchd") && c.status === "fail")).toBe(true)
    expect(cat.checks.find((c) => c.label.includes("launchd"))?.detail)
      .toContain("bot.ouro.test.heartbeat.plist")
  })

  it("passes launchd check when only paused habits exist", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/habits",
        "/tmp/home/Library/LaunchAgents",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/habits": ["heartbeat.md"],
        "/tmp/home/Library/LaunchAgents": ["com.other.plist"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/habits/heartbeat.md": "---\ntitle: Heartbeat\ncadence: 30m\nstatus: paused\n---\n\nCheck in.\n",
      }),
    })
    const cat = checkHabits(deps)
    expect(cat.checks.find((c) => c.label.includes("launchd"))).toEqual(expect.objectContaining({
      status: "pass",
      detail: "no active scheduled habits require launchd",
    }))
  })

  it("warns when a habit file cannot be read", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/habits",
        "/tmp/home/Library/LaunchAgents",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/habits": ["broken.md"],
        "/tmp/home/Library/LaunchAgents": [],
      }),
      readFileSync: readFileFor({}),
    })
    const cat = checkHabits(deps)
    expect(cat.checks.find((c) => c.label === "test.ouro habit files")).toEqual(expect.objectContaining({
      status: "warn",
      detail: "1 unreadable habit file(s)",
    }))
  })

  it("warns when habits dir is missing", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = checkHabits(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no habits directory")
  })

  it("does not require launchd when there are no active scheduled habits", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/habits",
        // LaunchAgents NOT in the set
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = checkHabits(deps)
    expect(cat.checks).toHaveLength(2)
    expect(cat.checks[0].label).toContain("habits dir")
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[1]).toEqual(expect.objectContaining({
      label: "test.ouro launchd plists",
      status: "pass",
      detail: "no active scheduled habits require launchd",
    }))
  })

  it("fails when active scheduled habits exist but LaunchAgents is missing", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/habits",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/habits": ["heartbeat.md"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/habits/heartbeat.md": "---\ntitle: Heartbeat\ncadence: 30m\nstatus: active\n---\n\nCheck in.\n",
      }),
    })
    const cat = checkHabits(deps)
    expect(cat.checks.find((c) => c.label.includes("launchd"))).toEqual(expect.objectContaining({
      status: "fail",
    }))
    expect(cat.checks.find((c) => c.label.includes("launchd"))?.detail).toContain("LaunchAgents")
  })

  it("does not require launchd for active scheduled habits on non-macOS platforms", () => {
    const deps = createMockDeps({
      platform: "linux",
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/habits",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/habits": ["heartbeat.md"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/habits/heartbeat.md": "---\ntitle: Heartbeat\ncadence: 30m\nstatus: active\n---\n\nCheck in.\n",
      }),
    })
    const cat = checkHabits(deps)
    expect(cat.checks.find((c) => c.label.includes("launchd"))).toEqual(expect.objectContaining({
      status: "pass",
    }))
    expect(cat.checks.find((c) => c.label.includes("launchd"))?.detail).toContain("not applicable on linux")
  })

  it("warns when no agents found", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": [] }),
    })
    const cat = checkHabits(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no agents")
  })
})

// ── Security checks ──

describe("checkSecurity", () => {
  it("skips a discovered agent whose config disappears before the security scan", () => {
    let configChecks = 0
    const deps = createMockDeps({
      existsSync: (target) => {
        if (target === "/tmp/bundles") return true
        if (target === "/tmp/bundles/test.ouro/agent.json") {
          configChecks += 1
          return configChecks === 1
        }
        return false
      },
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })

    const cat = checkSecurity(deps)

    expect(cat.checks.find((check) => check.label.includes("credential leak"))).toBeUndefined()
  })

  it("passes when agent.json has no leaked creds", () => {
    const config = JSON.stringify({ version: 2, humanFacing: { provider: "anthropic" } })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = checkSecurity(deps)
    expect(cat.name).toBe("Security")
    expect(cat.checks.find((c) => c.label.includes("credential leak"))?.status).toBe("pass")
  })

  it("does not inspect removed local credential files", () => {
    const config = JSON.stringify({ version: 2 })
    const readFileSync = vi.fn(readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }))
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/home/retired/test/secrets.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync,
    })
    const cat = checkSecurity(deps)
    expect(readFileSync).toHaveBeenCalledTimes(1)
    expect(cat.checks.find((c) => c.label.includes("credential leak"))?.status).toBe("pass")
  })

  it("warns when agent.json contains credential keys", () => {
    const config = JSON.stringify({ version: 2, apiKey: "sk-test123" })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/agent.json": config }),
    })
    const cat = checkSecurity(deps)
    expect(cat.checks.find((c) => c.label.includes("credential leak"))?.status).toBe("warn")
    expect(cat.checks.find((c) => c.label.includes("credential leak"))?.detail).toContain("apiKey")
  })

  it("fails credential leak check when agent.json unreadable", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: vi.fn().mockImplementation(() => { throw new Error("EACCES") }),
    })
    const cat = checkSecurity(deps)
    expect(cat.checks.find((c) => c.label.includes("credential leak"))?.status).toBe("fail")
    expect(cat.checks.find((c) => c.label.includes("credential leak"))?.detail).toContain("could not read")
  })

  it("skips credential leak check when agent.json does not exist", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        // agent.json NOT in the set
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = checkSecurity(deps)
    expect(cat.checks.find((c) => c.label.includes("credential leak"))).toBeUndefined()
  })

  it("does not inspect the removed machine-wide credential location", () => {
    const config = JSON.stringify({ version: 2 })
    const readFileSync = vi.fn(readFileFor({
      "/tmp/bundles/test.ouro/agent.json": config,
      "/tmp/secrets/agent.json": "not-json-with-secret-token",
    }))
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/secrets/test/secrets.json",
        "/tmp/secrets/agent.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      statSync: statFor({
        "/tmp/secrets/test/secrets.json": { mode: 0o600, size: 100 },
        "/tmp/secrets/agent.json": { mode: 0o644, size: 26 },
      }),
      readFileSync,
    })

    const cat = checkSecurity(deps)

    expect(readFileSync).not.toHaveBeenCalledWith("/tmp/secrets/agent.json")
    expect(cat.checks.find((c) => c.label.includes("machine provider credentials"))).toBeUndefined()
  })

  it("passes agent.json credential leak scan when no credential-looking keys are present", () => {
    const config = JSON.stringify({ version: 2 })
    const agentProviderSelectionPath = "/tmp/bundles/test.ouro/agent.json"
    const agentProviderSelectionWithoutLeak = JSON.stringify({
      schemaVersion: 1,
      machineId: "machine_unit6",
      updatedAt: "2026-04-12T22:21:00.000Z",
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: "2026-04-12T22:21:00.000Z",
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "bootstrap",
          updatedAt: "2026-04-12T22:21:00.000Z",
        },
      },
      readiness: {},
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/secrets/test/secrets.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      statSync: statFor({ "/tmp/secrets/test/secrets.json": { mode: 0o600, size: 100 } }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
        [agentProviderSelectionPath]: agentProviderSelectionWithoutLeak,
      }),
    })

    const cat = checkSecurity(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro credential leak",
      status: "pass",
      detail: "no credential keys in agent.json",
    }))
  })

  it("warns when bundle agent.json contains credential-looking keys without printing leaked values", () => {
    const config = JSON.stringify({ version: 2 })
    const agentProviderSelectionPath = "/tmp/bundles/test.ouro/agent.json"
    const agentProviderSelectionWithLeak = JSON.stringify({
      schemaVersion: 1,
      machineId: "machine_unit6",
      updatedAt: "2026-04-12T22:21:00.000Z",
      lanes: {
        outward: {
          provider: "anthropic",
          model: "claude-opus-4-6",
          source: "bootstrap",
          updatedAt: "2026-04-12T22:21:00.000Z",
        },
        inner: {
          provider: "minimax",
          model: "MiniMax-M2.5",
          source: "bootstrap",
          updatedAt: "2026-04-12T22:21:00.000Z",
        },
      },
      readiness: {},
      apiKey: "leaked-agent.json provider selection-secret",
    })
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/secrets/test/secrets.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      statSync: statFor({ "/tmp/secrets/test/secrets.json": { mode: 0o600, size: 100 } }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/agent.json": config,
        [agentProviderSelectionPath]: agentProviderSelectionWithLeak,
      }),
    })

    const cat = checkSecurity(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro credential leak",
      status: "warn",
      detail: expect.stringContaining("apiKey"),
    }))
    expect(JSON.stringify(cat)).not.toContain("leaked-agent.json provider selection-secret")
  })

  it("fails agent.json credential leak scan when agent.json is unreadable", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/bundles/test.ouro/agent.json",
        "/tmp/secrets/test/secrets.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      statSync: statFor({ "/tmp/secrets/test/secrets.json": { mode: 0o600, size: 100 } }),
      readFileSync: ((target: string) => {
        if (target === "/tmp/bundles/test.ouro/agent.json") throw new Error("unreadable")
        throw new Error(`unexpected read: ${target}`)
      }),
    })

    const cat = checkSecurity(deps)

    expect(cat.checks).toContainEqual(expect.objectContaining({
      label: "test.ouro credential leak",
      status: "fail",
      detail: "could not read agent.json",
    }))
  })

  it("warns when no agents found", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": [] }),
    })
    const cat = checkSecurity(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no agents")
  })
})

// ── Trip ledger checks ──

describe("checkTrips", () => {
  const ledgerJson = (overrides: Record<string, unknown> = {}): string => JSON.stringify({
    ledgerId: "ledger_slugger_xyz",
    privateKeyPem: "-----BEGIN PRIVATE KEY-----\nABC\n-----END PRIVATE KEY-----",
    ...overrides,
  })

  const nestedLedgerJson = (overrides: Record<string, unknown> = {}): string => JSON.stringify({
    ledger: { ledgerId: "ledger_slugger_nested" },
    privateKeyPem: "-----BEGIN PRIVATE KEY-----\nABC\n-----END PRIVATE KEY-----",
    ...overrides,
  })

  it("warns when no agents are found", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": [] }),
    })
    const cat = checkTrips(deps)
    expect(cat.name).toBe("Trips")
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no agent bundles")
  })

  it("passes when an agent has no trip ledger directory yet (optional feature)", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("no ledger directory")
  })

  it("warns when trips dir exists but ledger.json is missing", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/trips"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("trips/ exists but ledger.json missing")
  })

  it("warns when only legacy state/trips exists", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/state/trips",
        "/tmp/bundles/test.ouro/state/trips/ledger.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/state/trips/ledger.json": nestedLedgerJson() }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("legacy state/trips")
    expect(cat.checks[0].detail).toContain("durable trips/ missing")
  })

  it("fails when ledger.json is unparseable", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/trips/ledger.json": "{not json" }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("not valid JSON")
  })

  it("warns when ledger.json is missing the ledgerId field", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/trips/ledger.json": JSON.stringify({ privateKeyPem: "-----BEGIN PRIVATE KEY-----\nABC\n-----END PRIVATE KEY-----" }) }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("ledgerId")
  })

  it("fails when privateKeyPem is missing — encrypted records cannot be read", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/trips/ledger.json": JSON.stringify({ ledgerId: "lg" }) }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("privateKeyPem missing")
  })

  it("passes with record count when ledger is healthy", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
        "/tmp/bundles/test.ouro/trips/records",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/trips/records": ["trip_a.json", "trip_b.json", "ignore.txt"],
      }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/trips/ledger.json": ledgerJson() }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("ledger_slugger_xyz")
    expect(cat.checks[0].detail).toContain("2 records")
  })

  it("accepts the current nested trip ledger schema", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/trips/ledger.json": nestedLedgerJson() }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("ledger_slugger_nested")
  })

  it("warns when legacy state/trips differs from durable trips", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
        "/tmp/bundles/test.ouro/trips/records",
        "/tmp/bundles/test.ouro/trips/records/trip_a.json",
        "/tmp/bundles/test.ouro/state/trips",
        "/tmp/bundles/test.ouro/state/trips/ledger.json",
        "/tmp/bundles/test.ouro/state/trips/records",
        "/tmp/bundles/test.ouro/state/trips/records/trip_b.json",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/trips/records": ["trip_a.json", "ignore.txt"],
        "/tmp/bundles/test.ouro/state/trips/records": ["trip_b.json", "ignore.txt"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/state/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/trips/records/trip_a.json": "{}",
        "/tmp/bundles/test.ouro/state/trips/records/trip_b.json": "{}",
      }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("legacy state/trips differs")
  })

  it("warns when legacy state/trips has records but no legacy ledger", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
        "/tmp/bundles/test.ouro/trips/records",
        "/tmp/bundles/test.ouro/trips/records/trip_a.json",
        "/tmp/bundles/test.ouro/state/trips",
        "/tmp/bundles/test.ouro/state/trips/records",
        "/tmp/bundles/test.ouro/state/trips/records/trip_b.json",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/trips/records": ["trip_a.json"],
        "/tmp/bundles/test.ouro/state/trips/records": ["trip_b.json"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/trips/records/trip_a.json": "{}",
        "/tmp/bundles/test.ouro/state/trips/records/trip_b.json": "{}",
      }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("legacy state/trips differs")
  })

  it("warns when legacy state/trips has the same record path with different content", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
        "/tmp/bundles/test.ouro/trips/records",
        "/tmp/bundles/test.ouro/trips/records/trip_a.json",
        "/tmp/bundles/test.ouro/state/trips",
        "/tmp/bundles/test.ouro/state/trips/ledger.json",
        "/tmp/bundles/test.ouro/state/trips/records",
        "/tmp/bundles/test.ouro/state/trips/records/trip_a.json",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/trips/records": ["trip_a.json"],
        "/tmp/bundles/test.ouro/state/trips/records": ["trip_a.json"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/state/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/trips/records/trip_a.json": "{\"source\":\"durable\"}",
        "/tmp/bundles/test.ouro/state/trips/records/trip_a.json": "{\"source\":\"legacy\"}",
      }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("legacy state/trips differs")
  })

  it("passes when durable trips and legacy state/trips match", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
        "/tmp/bundles/test.ouro/trips/records",
        "/tmp/bundles/test.ouro/trips/records/trip_a.json",
        "/tmp/bundles/test.ouro/state/trips",
        "/tmp/bundles/test.ouro/state/trips/ledger.json",
        "/tmp/bundles/test.ouro/state/trips/records",
        "/tmp/bundles/test.ouro/state/trips/records/trip_a.json",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/trips/records": ["trip_a.json"],
        "/tmp/bundles/test.ouro/state/trips/records": ["trip_a.json"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/state/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/trips/records/trip_a.json": "{\"source\":\"same\"}",
        "/tmp/bundles/test.ouro/state/trips/records/trip_a.json": "{\"source\":\"same\"}",
      }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).not.toContain("legacy state/trips differs")
  })

  it("passes when durable trips and legacy state/trips have matching ledgers and no records", () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/trips",
        "/tmp/bundles/test.ouro/trips/ledger.json",
        "/tmp/bundles/test.ouro/state/trips",
        "/tmp/bundles/test.ouro/state/trips/ledger.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/trips/ledger.json": nestedLedgerJson(),
        "/tmp/bundles/test.ouro/state/trips/ledger.json": nestedLedgerJson(),
      }),
    })
    const cat = checkTrips(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("0 records")
  })
})

// ── Mailroom checks ──

describe("checkMailroom", () => {
  const registryJson = (overrides: Record<string, unknown> = {}): string => JSON.stringify({
    schemaVersion: 1,
    domain: "ouro.bot",
    mailboxes: [{ agentId: "test", mailboxId: "mb_x", canonicalAddress: "test@ouro.bot", keyId: "k", publicKeyPem: "pem", defaultPlacement: "imbox" }],
    sourceGrants: [],
    ...overrides,
  })

  it("warns when no agents found", async () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": [] }),
    })
    const cat = await checkMailroom(deps)
    expect(cat.name).toBe("Mailroom")
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no agent bundles")
  })

  it("passes when no mailroom dir (mail not connected)", async () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = await checkMailroom(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("not connected")
  })

  it("warns when state/mailroom dir exists but no registry.json", async () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/state/mailroom"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = await checkMailroom(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("registry.json missing")
  })

  it("fails when registry.json is unparseable", async () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/state/mailroom",
        "/tmp/bundles/test.ouro/state/mailroom/registry.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/state/mailroom/registry.json": "{not json" }),
    })
    const cat = await checkMailroom(deps)
    expect(cat.checks[0].status).toBe("fail")
    expect(cat.checks[0].detail).toContain("not valid JSON")
  })

  it("warns when registry has zero mailboxes", async () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/state/mailroom",
        "/tmp/bundles/test.ouro/state/mailroom/registry.json",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/test.ouro/state/mailroom/registry.json": registryJson({ mailboxes: [] }) }),
    })
    const cat = await checkMailroom(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no mailboxes")
  })

  it("passes with mailbox / message counts when healthy", async () => {
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/state/mailroom",
        "/tmp/bundles/test.ouro/state/mailroom/registry.json",
        "/tmp/bundles/test.ouro/state/mailroom/messages",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/state/mailroom/messages": ["mail_a.json", "mail_b.json", "mail_c.json", "skip.txt"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/state/mailroom/registry.json": registryJson({}),
      }),
    })
    const cat = await checkMailroom(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("1 mailbox")
    expect(cat.checks[0].detail).not.toContain("source grant")
    expect(cat.checks[0].detail).toContain("3 messages")
  })

  it("resolves the mail store from a fail-closed fresh runtime credential refresh", async () => {
    seedRuntimeConfig("test", {
      workSubstrate: { mode: "local" },
      mailroom: { storePath: "/tmp/bundles/test.ouro/state/mailroom" },
    })
    const refresh = vi.mocked(refreshRuntimeCredentialConfig)
    refresh.mockClear()
    const registryPath = "/tmp/bundles/test.ouro/state/mailroom/registry.json"
    const deps = createMockDeps({
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/test.ouro/state/mailroom",
        registryPath,
        "/tmp/bundles/test.ouro/state/mailroom/messages",
      ]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/state/mailroom/messages": ["mail_a.json"],
      }),
      readFileSync: readFileFor({ [registryPath]: registryJson() }),
    })

    const category = await checkMailroom(deps)

    expect(category.checks.find((check) => check.id === "mail.ingest_liveness")?.detail)
      .toContain("state/mailroom/messages")
    expect(refresh).toHaveBeenCalledWith("test", { preserveCachedOnFailure: false })
  })
})

// ── Friends checks ──

describe("checkFriends", () => {
  const friendJson = (overrides: Record<string, unknown> = {}): string => JSON.stringify({
    id: "test-friend",
    name: "Test Friend",
    trustLevel: "friend",
    externalIds: [],
    ...overrides,
  })

  it("warns when no agents found", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]),
      readdirSync: readdirFor({ "/tmp/bundles": [] }),
    })
    const cat = checkFriends(deps)
    expect(cat.name).toBe("Friends")
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no agent bundles")
  })

  it("passes when no friends directory (no friends recorded)", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
    })
    const cat = checkFriends(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("no friends directory")
  })

  it("passes with zero count when friends dir is empty", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/friends"]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/friends": [],
      }),
    })
    const cat = checkFriends(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toBe("0 friends recorded")
  })

  it("passes with trust-level breakdown when friends are healthy", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/friends"]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/friends": ["a.json", "b.json", "c.json", "d.json", "ignore.txt"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/friends/a.json": friendJson({ id: "a", trustLevel: "family" }),
        "/tmp/bundles/test.ouro/friends/b.json": friendJson({ id: "b", trustLevel: "family" }),
        "/tmp/bundles/test.ouro/friends/c.json": friendJson({ id: "c", trustLevel: "friend" }),
        "/tmp/bundles/test.ouro/friends/d.json": friendJson({ id: "d", trustLevel: "stranger" }),
      }),
    })
    const cat = checkFriends(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("4 friends")
    expect(cat.checks[0].detail).toContain("2 family")
    expect(cat.checks[0].detail).toContain("1 friend")
    expect(cat.checks[0].detail).toContain("1 stranger")
  })

  it("warns when some friend files are unparseable", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/friends"]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/friends": ["good.json", "bad.json"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/friends/good.json": friendJson(),
        "/tmp/bundles/test.ouro/friends/bad.json": "{not json",
      }),
    })
    const cat = checkFriends(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("1 unparseable")
  })

  it("counts a record with an unrecognized trust level under 'other'", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/friends"]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        "/tmp/bundles/test.ouro/friends": ["weird.json"],
      }),
      readFileSync: readFileFor({
        "/tmp/bundles/test.ouro/friends/weird.json": friendJson({ trustLevel: "blocked" }),
      }),
    })
    const cat = checkFriends(deps)
    expect(cat.checks[0].status).toBe("pass")
    expect(cat.checks[0].detail).toContain("1 other")
  })
})

// ── Disk checks ──

describe("checkLifecycle", () => {
  function ndjsonLine(ts: string, event: string, meta: Record<string, unknown> = {}): string {
    return JSON.stringify({ ts, level: "info", event, component: "daemon", message: "evt", meta }) + "\n"
  }

  it("warns when no daemon log is found", () => {
    const deps = createMockDeps({ existsSync: existsFor([]) })
    const cat = checkLifecycle(deps)
    expect(cat.name).toBe("Lifecycle")
    expect(cat.checks).toHaveLength(1)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no daemon.ndjson")
  })

  it("warns when an agent bundle exists but its daemon.ndjson does not", () => {
    // discoverAgents returns ['slugger.ouro'] (bundlesRoot exists), but the
    // log file inside it doesn't — the candidate-existsSync check fails.
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles"]), // bundlesRoot exists, log path doesn't
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
    })
    const cat = checkLifecycle(deps)
    expect(cat.checks[0].status).toBe("warn")
    expect(cat.checks[0].detail).toContain("no daemon.ndjson")
  })

  it("passes when last activity is recent", () => {
    const recentTs = new Date(Date.now() - 30_000).toISOString()
    const log = ndjsonLine(recentTs, "daemon.command_received")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.status).toBe("pass")
    expect(activity?.detail).toContain("daemon.command_received")
  })

  it("reads a lifecycle log once when machine-local and bundle-local paths coincide", () => {
    const recentTs = new Date(Date.now() - 30_000).toISOString()
    const logsDir = "/tmp/bundles/slugger.ouro/state/daemon/logs"
    const logPath = `${logsDir}/daemon.ndjson`
    const readFileSync = vi.fn(readFileFor({ [logPath]: ndjsonLine(recentTs, "daemon.command_received") }))
    const deps = createMockDeps({
      daemonLogsDir: logsDir,
      existsSync: existsFor(["/tmp/bundles", logPath]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync,
    })

    const cat = checkLifecycle(deps)

    expect(cat.checks.find((c) => c.label === "recent daemon activity")?.status).toBe("pass")
    expect(readFileSync).toHaveBeenCalledTimes(1)
    expect(readFileSync).toHaveBeenCalledWith(logPath)
  })

  it("warns when last activity is older than 5 minutes", () => {
    const staleTs = new Date(Date.now() - 10 * 60 * 1000).toISOString()
    const log = ndjsonLine(staleTs, "senses.shared_turn_end")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.status).toBe("warn")
    expect(activity?.detail).toContain("silent or stopped")
  })

  it("uses the machine-local daemon log when bundle-local daemon logs are stale", () => {
    const staleTs = new Date(Date.now() - 10 * 60 * 1000).toISOString()
    const recentTs = new Date(Date.now() - 30_000).toISOString()
    const deps = createMockDeps({
      daemonLogsDir: "/tmp/ouro/daemon/logs",
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson",
        "/tmp/ouro/daemon/logs/daemon.ndjson",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({
        "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": ndjsonLine(staleTs, "heart.mailbox_session_envelope_read"),
        "/tmp/ouro/daemon/logs/daemon.ndjson": ndjsonLine(recentTs, "daemon.command_received"),
      }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.status).toBe("pass")
    expect(activity?.detail).toContain("daemon.command_received")
  })

  it("warns when the machine-local daemon log is unreadable even if bundle logs are readable", () => {
    const recentTs = new Date(Date.now() - 30_000).toISOString()
    const deps = createMockDeps({
      daemonLogsDir: "/tmp/ouro/daemon/logs",
      existsSync: existsFor([
        "/tmp/bundles",
        "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson",
        "/tmp/ouro/daemon/logs/daemon.ndjson",
      ]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: (p: string) => {
        if (p === "/tmp/ouro/daemon/logs/daemon.ndjson") throw new Error("EACCES")
        return ndjsonLine(recentTs, "daemon.command_received")
      },
    })
    const cat = checkLifecycle(deps)
    const readable = cat.checks.find((c) => c.label === "daemon log readable")
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(readable?.status).toBe("warn")
    expect(readable?.detail).toContain("EACCES")
    expect(activity?.status).toBe("pass")
  })

  it("counts daemon restarts in the last hour", () => {
    const now = Date.now()
    const log = [
      ndjsonLine(new Date(now - 30 * 60 * 1000).toISOString(), "daemon.daemon_started"),
      ndjsonLine(new Date(now - 20 * 60 * 1000).toISOString(), "daemon.daemon_started"),
      ndjsonLine(new Date(now - 60 * 1000).toISOString(), "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const restarts = cat.checks.find((c) => c.label === "daemon restarts (last hour)")
    expect(restarts?.status).toBe("pass")
    expect(restarts?.detail).toContain("2 restarts")
  })

  it("warns when restart count is high (churn)", () => {
    const now = Date.now()
    const lines: string[] = []
    for (let i = 0; i < 5; i++) {
      lines.push(ndjsonLine(new Date(now - (5 - i) * 60 * 1000).toISOString(), "daemon.daemon_started"))
    }
    lines.push(ndjsonLine(new Date(now - 1000).toISOString(), "daemon.command_received"))
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": lines.join("") }),
    })
    const cat = checkLifecycle(deps)
    const restarts = cat.checks.find((c) => c.label === "daemon restarts (last hour)")
    expect(restarts?.status).toBe("warn")
    expect(restarts?.detail).toContain("high churn")
  })

  it("reports cli_version_install_end events with versions", () => {
    const now = Date.now()
    const log = [
      ndjsonLine(new Date(now - 10 * 60 * 1000).toISOString(), "daemon.cli_version_install_end", { version: "0.1.0-alpha.493" }),
      ndjsonLine(new Date(now - 1000).toISOString(), "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const installs = cat.checks.find((c) => c.label === "version installs (last hour)")
    expect(installs?.status).toBe("pass")
    expect(installs?.detail).toContain("alpha.493")
  })

  it("warns on agent_process_error events with the reason", () => {
    const now = Date.now()
    const log = [
      ndjsonLine(new Date(now - 5 * 60 * 1000).toISOString(), "daemon.agent_process_error", { agent: "slugger", reason: "ENOENT" }),
      ndjsonLine(new Date(now - 1000).toISOString(), "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const errors = cat.checks.find((c) => c.label === "agent process errors (last hour)")
    expect(errors?.status).toBe("warn")
    expect(errors?.detail).toContain("slugger: ENOENT")
  })

  it("ignores events older than one hour", () => {
    const oldTs = new Date(Date.now() - 2 * 60 * 60 * 1000).toISOString()
    const recentTs = new Date(Date.now() - 30_000).toISOString()
    const log = [
      ndjsonLine(oldTs, "daemon.daemon_started"),
      ndjsonLine(recentTs, "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const restarts = cat.checks.find((c) => c.label === "daemon restarts (last hour)")
    // Old daemon_started is outside the hour cutoff and not counted.
    expect(restarts).toBeUndefined()
  })

  it("handles malformed ndjson lines gracefully", () => {
    const recentTs = new Date(Date.now() - 1000).toISOString()
    const log = [
      "not valid json\n",
      JSON.stringify({ ts: "not a date", event: "wat" }) + "\n",
      ndjsonLine(recentTs, "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.status).toBe("pass")
    expect(activity?.detail).toContain("daemon.command_received")
  })

  it("fails if the log read throws", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: () => { throw new Error("EACCES") },
    })
    const cat = checkLifecycle(deps)
    const readable = cat.checks.find((c) => c.label === "daemon log readable")
    expect(readable?.status).toBe("fail")
    expect(readable?.detail).toContain("EACCES")
  })

  it("falls back to 'unknown' when agent_process_error meta lacks reason/agent fields", () => {
    const recentTs = new Date(Date.now() - 1000).toISOString()
    const log = [
      ndjsonLine(recentTs, "daemon.agent_process_error", {}), // missing reason and agent
      ndjsonLine(recentTs, "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const errors = cat.checks.find((c) => c.label === "agent process errors (last hour)")
    expect(errors?.detail).toContain("unknown: unknown")
  })

  it("uses singular 'restart' when count is 1", () => {
    const now = Date.now()
    const log = [
      ndjsonLine(new Date(now - 30 * 60 * 1000).toISOString(), "daemon.daemon_started"),
      ndjsonLine(new Date(now - 1000).toISOString(), "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const restarts = cat.checks.find((c) => c.label === "daemon restarts (last hour)")
    expect(restarts?.detail).toContain("1 restart")
    expect(restarts?.detail).not.toContain("1 restarts")
  })

  it("truncates the agent_process_error detail when more than 3 errors", () => {
    const now = Date.now()
    const lines: string[] = []
    for (let i = 0; i < 5; i++) {
      lines.push(ndjsonLine(new Date(now - (5 - i) * 60 * 1000).toISOString(), "daemon.agent_process_error", { agent: `a${i}`, reason: `r${i}` }))
    }
    lines.push(ndjsonLine(new Date(now - 1000).toISOString(), "daemon.command_received"))
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": lines.join("") }),
    })
    const cat = checkLifecycle(deps)
    const errors = cat.checks.find((c) => c.label === "agent process errors (last hour)")
    expect(errors?.detail).toContain("5 errors")
    expect(errors?.detail).toContain("...")
  })

  it("formats activity age in seconds when under one minute", () => {
    const log = ndjsonLine(new Date(Date.now() - 5_000).toISOString(), "daemon.command_received")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.detail).toMatch(/\d+s ago/)
  })

  it("trims to last 5000 lines when log is huge", () => {
    const lines: string[] = []
    // 10000 lines, the first 5000 should be ignored
    for (let i = 0; i < 5000; i++) {
      lines.push(ndjsonLine(new Date(Date.now() - 24 * 60 * 60 * 1000).toISOString(), "daemon.update_check"))
    }
    // Recent activity in last 5000 lines
    for (let i = 0; i < 5000; i++) {
      lines.push(ndjsonLine(new Date(Date.now() - 1000 - i).toISOString(), "daemon.command_received"))
    }
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": lines.join("") }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.status).toBe("pass")
  })

  it("skips entries missing ts or event fields", () => {
    const recentTs = new Date(Date.now() - 1000).toISOString()
    const log = [
      JSON.stringify({ event: "daemon.daemon_started" }) + "\n", // no ts
      JSON.stringify({ ts: recentTs, message: "no event field" }) + "\n",
      JSON.stringify({ ts: "garbage-not-iso-date", event: "x" }) + "\n", // bad ts
      ndjsonLine(recentTs, "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.status).toBe("pass")
    expect(activity?.detail).toContain("daemon.command_received")
  })

  it("handles cli_version_install_end with no version meta", () => {
    const recentTs = new Date(Date.now() - 1000).toISOString()
    const log = [
      ndjsonLine(recentTs, "daemon.cli_version_install_end", {}), // no version key
      ndjsonLine(recentTs, "daemon.command_received"),
    ].join("")
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": log }),
    })
    const cat = checkLifecycle(deps)
    const installs = cat.checks.find((c) => c.label === "version installs (last hour)")
    // installCount > 0 but no versions → detail says installed: (empty)
    expect(installs?.status).toBe("pass")
    expect(installs?.detail).toBe("installed: ")
  })

  it("warns when file exists but contains no parseable entries", () => {
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson"]),
      readdirSync: readdirFor({ "/tmp/bundles": ["slugger.ouro"] }),
      readFileSync: readFileFor({ "/tmp/bundles/slugger.ouro/state/daemon/logs/daemon.ndjson": "garbage\nnot json\n" }),
    })
    const cat = checkLifecycle(deps)
    const activity = cat.checks.find((c) => c.label === "recent daemon activity")
    expect(activity?.status).toBe("warn")
    expect(activity?.detail).toContain("no parseable events")
  })
})

describe("checkMemory", () => {
  const meminfo = (availableKb: number | null) => [
    "MemTotal:        1011712 kB",
    "MemFree:          102400 kB",
    ...(availableKb === null ? [] : [`MemAvailable:    ${String(availableKb).padStart(7)} kB`]),
  ].join("\n")
  const linuxDeps = (files: Record<string, string>) => createMockDeps({
    platform: "linux",
    readFileSync: (p: string) => {
      if (p in files) return files[p]!
      throw new Error(`ENOENT: ${p}`)
    },
  })

  it("is not measured off Linux", () => {
    expect(checkMemory(createMockDeps({ platform: "darwin" }))).toEqual({
      name: "Memory",
      checks: [{ label: "available memory", status: "pass", detail: "MemAvailable is measured on Linux only (this host is darwin)" }],
    })
  })

  it("passes above the default floor and warns below it", () => {
    expect(checkMemory(linuxDeps({ "/proc/meminfo": meminfo(640 * 1024) })).checks[0]).toEqual({
      label: "available memory", status: "pass", detail: "640 MB available of 988 MB (default 250 MB)",
    })
    expect(checkMemory(linuxDeps({ "/proc/meminfo": meminfo(200 * 1024) })).checks[0]).toMatchObject({
      status: "warn", detail: "200 MB available of 988 MB, below the 250 MB default; the supervisor waits for memory before starting the daemon",
    })
  })

  it("uses the installed sysv service's floor", () => {
    const service = "#!/bin/sh\nMIN_MEM_AVAILABLE_KB=409600\n"
    expect(checkMemory(linuxDeps({ "/proc/meminfo": meminfo(300 * 1024), "/etc/init.d/S99ouro": service })).checks[0]).toMatchObject({
      status: "warn", detail: expect.stringContaining("below the 400 MB service floor"),
    })
    expect(checkMemory(linuxDeps({ "/proc/meminfo": meminfo(640 * 1024), "/etc/init.d/S99ouro": "MIN_MEM_AVAILABLE_KB=0\n" })).checks[0]).toMatchObject({
      status: "pass", detail: expect.stringContaining("(default 250 MB)"),
    })
    expect(checkMemory(linuxDeps({ "/proc/meminfo": meminfo(640 * 1024), "/etc/init.d/S99ouro": "#!/bin/sh\n" })).checks[0]).toMatchObject({
      status: "pass", detail: expect.stringContaining("(default 250 MB)"),
    })
  })

  it("warns when /proc/meminfo cannot be read or has no MemAvailable, and copes without MemTotal", () => {
    expect(checkMemory(linuxDeps({})).checks[0]).toMatchObject({ status: "warn", detail: expect.stringContaining("cannot read /proc/meminfo: ENOENT") })
    const nonError = createMockDeps({ platform: "linux", readFileSync: () => { throw "denied" } })
    expect(checkMemory(nonError).checks[0]).toMatchObject({ status: "warn", detail: "cannot read /proc/meminfo: denied" })
    expect(checkMemory(linuxDeps({ "/proc/meminfo": meminfo(null) })).checks[0]).toMatchObject({ status: "warn", detail: "/proc/meminfo has no MemAvailable line" })
    expect(checkMemory(linuxDeps({ "/proc/meminfo": "MemAvailable:     655360 kB" })).checks[0]).toMatchObject({ status: "pass", detail: "640 MB available (default 250 MB)" })
  })
})

describe("checkDisk", () => {
  it("passes when logs dir exists with reasonable size", () => {
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"], [logsDir]: ["daemon.log"] }),
      statSync: statFor({
        [`${logsDir}/daemon.log`]: { mode: 0o644, size: 5000 },
      }),
    })
    const cat = checkDisk(deps)
    expect(cat.name).toBe("Disk")
    expect(cat.checks.find((c) => c.label.includes("log size"))?.status).toBe("pass")
    expect(cat.checks.find((c) => c.label.includes("log size"))?.label).toBe("test.ouro daemon log size")
    expect(cat.checks.find((c) => c.label.includes("bundles root"))?.status).toBe("pass")
  })

  it("warns when log directory is missing", () => {
    const bundleDir = "/tmp/bundles/test.ouro"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", `${bundleDir}/agent.json`]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"] }),
      lstatSync: vi.fn(() => ({
        isDirectory: () => true,
        isFile: () => false,
        isSymbolicLink: () => false,
      })),
      realpathSync: vi.fn((filePath: string) => filePath),
    } as Partial<DoctorDeps> & {
      lstatSync: (filePath: string) => { isDirectory: () => boolean; isFile: () => boolean; isSymbolicLink: () => boolean }
      realpathSync: (filePath: string) => string
    })
    const cat = checkDisk(deps)
    expect(cat.checks.find((c) => c.label.includes("logs dir"))?.status).toBe("warn")
    expect(cat.checks.find((c) => c.label.includes("logs dir"))?.detail).toContain("/tmp/bundles/test.ouro/state/daemon/logs")
    expect(deps.lstatSync).toHaveBeenCalledWith(bundleDir)
  })

  it("warns when an active log stream is over the rotation threshold", () => {
    const bigSize = 150 * 1024 * 1024 // 150MB
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"], [logsDir]: ["big.log"] }),
      statSync: statFor({
        [`${logsDir}/big.log`]: { mode: 0o644, size: bigSize },
      }),
      lstatSync: vi.fn((filePath: string) => ({
        isDirectory: () => filePath !== `${logsDir}/big.log`,
        isFile: () => filePath === `${logsDir}/big.log`,
        isSymbolicLink: () => false,
      })),
      realpathSync: vi.fn((filePath: string) => filePath),
    } as Partial<DoctorDeps> & {
      lstatSync: (filePath: string) => { isDirectory: () => boolean; isFile: () => boolean; isSymbolicLink: () => boolean }
      realpathSync: (filePath: string) => string
    })
    const cat = checkDisk(deps)
    const check = cat.checks.find((c) => c.label.includes("log size"))
    expect(check?.status).toBe("warn")
    expect(check?.detail).toContain("ouro logs prune --agent test")
    expect(check?.detail).not.toContain("`ouro logs prune`")
  })

  it("does not offer a prune command for a symlinked bundle", () => {
    const bigSize = 150 * 1024 * 1024
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"], [logsDir]: ["big.log"] }),
      statSync: statFor({ [`${logsDir}/big.log`]: { mode: 0o644, size: bigSize } }),
      lstatSync: vi.fn(() => ({ isDirectory: () => true, isSymbolicLink: () => true })),
      realpathSync: vi.fn((filePath: string) => filePath),
    } as Partial<DoctorDeps> & {
      lstatSync: (filePath: string) => { isDirectory: () => boolean; isSymbolicLink: () => boolean }
      realpathSync: (filePath: string) => string
    })

    const detail = checkDisk(deps).checks.find((c) => c.label.includes("log size"))?.detail
    expect(detail).not.toContain("ouro logs prune")
  })

  it("does not offer a prune command when the canonical logs path resolves outside the bundle", () => {
    const bigSize = 150 * 1024 * 1024
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"], [logsDir]: ["big.log"] }),
      statSync: statFor({ [`${logsDir}/big.log`]: { mode: 0o644, size: bigSize } }),
      lstatSync: vi.fn((filePath: string) => ({
        isDirectory: () => filePath === "/tmp/bundles/test.ouro" || filePath === logsDir,
        isSymbolicLink: () => false,
        isFile: () => filePath === `${logsDir}/big.log`,
      })),
      realpathSync: vi.fn((filePath: string) => filePath === logsDir ? "/tmp/outside/logs" : filePath),
    } as Partial<DoctorDeps> & {
      lstatSync: (filePath: string) => { isDirectory: () => boolean; isSymbolicLink: () => boolean; isFile: () => boolean }
      realpathSync: (filePath: string) => string
    })

    const detail = checkDisk(deps).checks.find((c) => c.label.includes("log size"))?.detail
    expect(detail).not.toContain("ouro logs prune")
  })

  it("does not offer a prune command when a managed log entry stat omits isFile", () => {
    const bigSize = 150 * 1024 * 1024
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", "/tmp/bundles/test.ouro/agent.json", logsDir]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"], [logsDir]: ["big.log"] }),
      statSync: statFor({ [`${logsDir}/big.log`]: { mode: 0o644, size: bigSize } }),
      lstatSync: vi.fn((filePath: string) => ({
        isDirectory: () => filePath === "/tmp/bundles/test.ouro" || filePath === logsDir,
        isSymbolicLink: () => false,
      })),
      realpathSync: vi.fn((filePath: string) => filePath),
    } as Partial<DoctorDeps> & {
      lstatSync: (filePath: string) => { isDirectory: () => boolean; isSymbolicLink: () => boolean }
      realpathSync: (filePath: string) => string
    })

    const detail = checkDisk(deps).checks.find((c) => c.label.includes("log size"))?.detail
    expect(deps.lstatSync).toHaveBeenCalledWith(`${logsDir}/big.log`)
    expect(detail).not.toContain("ouro logs prune")
  })

  it("passes when compressed generations push total over 100MB but active streams are under threshold", () => {
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        [logsDir]: ["daemon.ndjson", "ouro-bot.1.ndjson.gz", "ouro-bot.2.ndjson.gz"],
      }),
      statSync: statFor({
        [`${logsDir}/daemon.ndjson`]: { mode: 0o644, size: 14 * 1024 * 1024 },
        [`${logsDir}/ouro-bot.1.ndjson.gz`]: { mode: 0o644, size: 80 * 1024 * 1024 },
        [`${logsDir}/ouro-bot.2.ndjson.gz`]: { mode: 0o644, size: 60 * 1024 * 1024 },
      }),
    })
    const cat = checkDisk(deps)
    expect(cat.checks.find((c) => c.label.includes("log size"))?.status).toBe("pass")
  })

  it("passes when compressed generations push total over 500MB but active streams are under threshold", () => {
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({
        "/tmp/bundles": ["test.ouro"],
        [logsDir]: ["daemon.ndjson", "ouro-bot.1.ndjson.gz", "ouro-bot.2.ndjson.gz"],
      }),
      statSync: statFor({
        [`${logsDir}/daemon.ndjson`]: { mode: 0o644, size: 14 * 1024 * 1024 },
        [`${logsDir}/ouro-bot.1.ndjson.gz`]: { mode: 0o644, size: 300 * 1024 * 1024 },
        [`${logsDir}/ouro-bot.2.ndjson.gz`]: { mode: 0o644, size: 260 * 1024 * 1024 },
      }),
    })
    const cat = checkDisk(deps)
    expect(cat.checks.find((c) => c.label.includes("log size"))?.status).toBe("pass")
  })

  it("fails when active log files are over 500MB", () => {
    const hugeSize = 600 * 1024 * 1024 // 600MB
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"], [logsDir]: ["huge.log"] }),
      statSync: statFor({
        [`${logsDir}/huge.log`]: { mode: 0o644, size: hugeSize },
      }),
      lstatSync: vi.fn((filePath: string) => ({
        isDirectory: () => filePath !== `${logsDir}/huge.log`,
        isFile: () => filePath === `${logsDir}/huge.log`,
        isSymbolicLink: () => false,
      })),
      realpathSync: vi.fn((filePath: string) => filePath),
    } as Partial<DoctorDeps> & {
      lstatSync: (filePath: string) => { isDirectory: () => boolean; isFile: () => boolean; isSymbolicLink: () => boolean }
      realpathSync: (filePath: string) => string
    })
    const cat = checkDisk(deps)
    const check = cat.checks.find((c) => c.label.includes("log size"))
    expect(check?.status).toBe("fail")
    expect(check?.detail).toContain("500MB")
    expect(check?.detail).toContain("ouro logs prune --agent test")
  })

  it("warns when bundles root missing", () => {
    const deps = createMockDeps({
      existsSync: existsFor([]),
      readdirSync: readdirFor({}),
    })
    const cat = checkDisk(deps)
    expect(cat.checks.find((c) => c.label.includes("bundles root"))?.status).toBe("warn")
  })

  it("handles statSync failure on individual log files gracefully", () => {
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: readdirFor({ "/tmp/bundles": ["test.ouro"], [logsDir]: ["bad.log"] }),
      statSync: vi.fn().mockImplementation(() => { throw new Error("EACCES") }),
    })
    const cat = checkDisk(deps)
    // Should still produce a result (0 bytes counted)
    expect(cat.checks.find((c) => c.label.includes("log size"))?.status).toBe("pass")
  })

  it("handles readdirSync failure on logs dir gracefully", () => {
    const logsDir = "/tmp/bundles/test.ouro/state/daemon/logs"
    const deps = createMockDeps({
      existsSync: existsFor(["/tmp/bundles", logsDir]),
      readdirSync: vi.fn().mockImplementation((path: string) => {
        if (path === "/tmp/bundles") return ["test.ouro"]
        throw new Error("EACCES")
      }),
    })
    const cat = checkDisk(deps)
    // Should still produce a result with 0 bytes (catch absorbs error)
    expect(cat.checks.find((c) => c.label.includes("log size"))?.status).toBe("pass")
  })
})
