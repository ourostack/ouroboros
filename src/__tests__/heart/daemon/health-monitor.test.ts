import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { HealthMonitor, readDiskFreeBytes, readDiskUsagePercent } from "../../../heart/daemon/health-monitor"

describe("HealthMonitor", () => {
  it("reports all checks as ok when snapshots, jobs, and disk usage are healthy", async () => {
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
      },
      scheduler: {
        listJobs: () => [{ id: "daily-review", lastRun: "2026-03-07T00:00:00.000Z" }],
      },
    })

    await expect(monitor.runChecks()).resolves.toEqual([
      { name: "agent-processes", status: "ok", message: "all managed agents running" },
      { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
      { name: "disk-space", status: "ok", message: "disk usage healthy (0%)" },
    ])
  })

  it("keeps a defensive copy of the latest health results", async () => {
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
      },
      scheduler: {
        listJobs: () => [{ id: "daily-review", lastRun: "2026-03-07T00:00:00.000Z" }],
      },
    })

    const results = await monitor.runChecks()
    results[0]!.status = "critical"
    const latest = monitor.getLastResults()
    latest[0]!.status = "warn"

    expect(monitor.getLastResults()[0]).toEqual({
      name: "agent-processes",
      status: "ok",
      message: "all managed agents running",
    })
  })

  it("treats never-run jobs as pending first run without paging alerts", async () => {
    const alertSink = vi.fn(async () => undefined)
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
      },
      scheduler: {
        listJobs: () => [{ id: "habit-hourly", lastRun: null }],
      },
      diskUsagePercent: () => 85,
      alertSink,
    })

    await expect(monitor.runChecks()).resolves.toEqual([
      { name: "agent-processes", status: "ok", message: "all managed agents running" },
      { name: "cron-health", status: "ok", message: "cron jobs are healthy; pending first run: habit-hourly" },
      { name: "disk-space", status: "warn", message: "disk usage high (85%)" },
    ])
    expect(alertSink).not.toHaveBeenCalled()
  })

  it("warns when scheduler jobs are only covered by timer fallback", async () => {
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
      },
      scheduler: {
        listJobs: () => [{ id: "slugger:rsvp-wedding:cadence", lastRun: null }],
        listDegradedJobs: () => [{
          id: "habit:rsvp-wedding",
          reason: "cron registration failed — using timer fallback",
        }],
      },
    })

    await expect(monitor.runChecks()).resolves.toEqual([
      { name: "agent-processes", status: "ok", message: "all managed agents running" },
      {
        name: "cron-health",
        status: "warn",
        message: "cron jobs degraded; timer fallback active: habit:rsvp-wedding (cron registration failed — using timer fallback)",
      },
      { name: "disk-space", status: "ok", message: "disk usage healthy (0%)" },
    ])
  })

  it("uses the default no-op alert sink when critical status is detected", async () => {
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [{ name: "slugger", status: "stopped" }],
      },
      scheduler: {
        listJobs: () => [{ id: "hourly-check", lastRun: "2026-03-07T00:00:00.000Z" }],
      },
      diskUsagePercent: () => 10,
    })

    await expect(monitor.runChecks()).resolves.toEqual([
      {
        name: "agent-processes",
        status: "critical",
        message: "non-running agents: slugger",
      },
      { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
      { name: "disk-space", status: "ok", message: "disk usage healthy (10%)" },
    ])
  })

  it("includes agent error reasons and fix hints in critical process messages", async () => {
    const alertSink = vi.fn(async () => undefined)
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [{
          name: "ouroboros",
          status: "crashed",
          errorReason: "secrets.json is missing providers.github-copilot section",
          fixHint: "Run 'ouro auth ouroboros'",
        }],
      },
      scheduler: {
        listJobs: () => [{ id: "hourly-check", lastRun: "2026-03-07T00:00:00.000Z" }],
      },
      diskUsagePercent: () => 10,
      alertSink,
    })

    const results = await monitor.runChecks()

    expect(results[0]).toEqual({
      name: "agent-processes",
      status: "critical",
      message: "non-running agents: ouroboros (secrets.json is missing providers.github-copilot section; fix: Run 'ouro auth ouroboros')",
    })
    expect(alertSink).toHaveBeenCalledWith(
      "[critical] agent-processes: non-running agents: ouroboros (secrets.json is missing providers.github-copilot section; fix: Run 'ouro auth ouroboros')",
    )
  })

  it("reports critical status for non-running agents and disk exhaustion and alerts for each", async () => {
    const alertSink = vi.fn(async () => undefined)
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [
          { name: "slugger", status: "running" },
          { name: "ouroboros", status: "crashed" },
        ],
      },
      scheduler: {
        listJobs: () => [{ id: "nightly-reconcile", lastRun: "2026-03-07T00:00:00.000Z" }],
      },
      diskUsagePercent: () => 95,
      alertSink,
    })

    await expect(monitor.runChecks()).resolves.toEqual([
      {
        name: "agent-processes",
        status: "critical",
        message: "non-running agents: ouroboros",
      },
      { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
      { name: "disk-space", status: "critical", message: "disk usage critical (95%)" },
    ])
    expect(alertSink).toHaveBeenCalledTimes(2)
    expect(alertSink).toHaveBeenNthCalledWith(
      1,
      "[critical] agent-processes: non-running agents: ouroboros",
    )
    expect(alertSink).toHaveBeenNthCalledWith(2, "[critical] disk-space: disk usage critical (95%)")
  })

  it("says plainly when disk usage can't be read, instead of reporting it healthy", async () => {
    const monitor = new HealthMonitor({
      processManager: { listAgentSnapshots: () => [{ name: "slugger", status: "running" }] },
      scheduler: { listJobs: () => [{ id: "nightly", lastRun: "2026-03-07T00:00:00.000Z" }] },
      diskUsagePercent: () => null,
    })

    await expect(monitor.runChecks()).resolves.toContainEqual({
      name: "disk-space",
      status: "warn",
      message: "disk usage could not be read",
    })
  })

  it("includes the bundle sync check and reports a throwing checker as a warning", async () => {
    const base = {
      processManager: { listAgentSnapshots: () => [{ name: "slugger", status: "running" }] },
      scheduler: { listJobs: () => [{ id: "nightly", lastRun: "2026-03-07T00:00:00.000Z" }] },
      diskUsagePercent: () => 10,
    }
    const failing = new HealthMonitor({
      ...base,
      bundleSyncChecker: () => [{ name: "bundle-sync", status: "warn", message: "ouroboros: sync failing" }],
    })
    await expect(failing.runChecks()).resolves.toContainEqual({ name: "bundle-sync", status: "warn", message: "ouroboros: sync failing" })

    const throwing = new HealthMonitor({
      ...base,
      bundleSyncChecker: () => {
        throw new Error("unreadable bundles root")
      },
    })
    await expect(throwing.runChecks()).resolves.toContainEqual({
      name: "bundle-sync",
      status: "warn",
      message: "bundle sync check failed: unreadable bundles root",
    })

    const throwingString = new HealthMonitor({
      ...base,
      bundleSyncChecker: () => {
        throw "nope" // eslint-disable-line no-throw-literal
      },
    })
    await expect(throwingString.runChecks()).resolves.toContainEqual({
      name: "bundle-sync",
      status: "warn",
      message: "bundle sync check failed: nope",
    })
  })

  it("includes injectable Sentinel health results and alerts on blocked Sentinel state", async () => {
    const alertSink = vi.fn(async () => undefined)
    const sentinelChecker = vi.fn(async () => [
      {
        name: "context-loss-sentinel:slugger",
        status: "critical" as const,
        message: "Sentinel blocked: provider:outward live check failed",
      },
      {
        name: "context-loss-sentinel:ouroboros",
        status: "warn" as const,
        message: "Sentinel watch: inner credentials not loaded",
      },
    ])
    const monitor = new HealthMonitor({
      processManager: {
        listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
      },
      scheduler: {
        listJobs: () => [{ id: "nightly-reconcile", lastRun: "2026-03-07T00:00:00.000Z" }],
      },
      diskUsagePercent: () => 10,
      alertSink,
      sentinelChecker,
    } as any)

    const results = await monitor.runChecks()

    expect(sentinelChecker).toHaveBeenCalledTimes(1)
    expect(results).toEqual([
      { name: "agent-processes", status: "ok", message: "all managed agents running" },
      { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
      { name: "disk-space", status: "ok", message: "disk usage healthy (10%)" },
      {
        name: "context-loss-sentinel:slugger",
        status: "critical",
        message: "Sentinel blocked: provider:outward live check failed",
      },
      {
        name: "context-loss-sentinel:ouroboros",
        status: "warn",
        message: "Sentinel watch: inner credentials not loaded",
      },
    ])
    expect(alertSink).toHaveBeenCalledTimes(1)
    expect(alertSink).toHaveBeenCalledWith(
      "[critical] context-loss-sentinel:slugger: Sentinel blocked: provider:outward live check failed",
    )
  })

  describe("periodic scheduling", () => {
    beforeEach(() => {
      vi.useFakeTimers()
    })

    afterEach(() => {
      vi.useRealTimers()
    })

    function createMonitor() {
      return new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
      })
    }

    it("calls runChecks on the specified interval", async () => {
      const monitor = createMonitor()
      const spy = vi.spyOn(monitor, "runChecks")

      monitor.startPeriodicChecks(5000)
      expect(spy).not.toHaveBeenCalled()

      await vi.advanceTimersByTimeAsync(5000)
      expect(spy).toHaveBeenCalledTimes(1)

      await vi.advanceTimersByTimeAsync(5000)
      expect(spy).toHaveBeenCalledTimes(2)

      monitor.stopPeriodicChecks()
    })

    it("stopPeriodicChecks clears the interval", async () => {
      const monitor = createMonitor()
      const spy = vi.spyOn(monitor, "runChecks")

      monitor.startPeriodicChecks(5000)
      await vi.advanceTimersByTimeAsync(5000)
      expect(spy).toHaveBeenCalledTimes(1)

      monitor.stopPeriodicChecks()

      await vi.advanceTimersByTimeAsync(10000)
      expect(spy).toHaveBeenCalledTimes(1)
    })

    it("calling startPeriodicChecks twice does not create duplicate intervals", async () => {
      const monitor = createMonitor()
      const spy = vi.spyOn(monitor, "runChecks")

      monitor.startPeriodicChecks(5000)
      monitor.startPeriodicChecks(5000)

      await vi.advanceTimersByTimeAsync(5000)
      expect(spy).toHaveBeenCalledTimes(1)

      monitor.stopPeriodicChecks()
    })

    it("stopPeriodicChecks is safe to call when not started", () => {
      const monitor = createMonitor()
      expect(() => monitor.stopPeriodicChecks()).not.toThrow()
    })
  })

  describe("onCriticalAgent callback", () => {
    it("invokes onCriticalAgent with agent names from critical agent-process results", async () => {
      const onCriticalAgent = vi.fn()
      const monitor = new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [
            { name: "slugger", status: "stopped" },
            { name: "ouroboros", status: "running" },
          ],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
        onCriticalAgent,
      })

      await monitor.runChecks()
      expect(onCriticalAgent).toHaveBeenCalledTimes(1)
      expect(onCriticalAgent).toHaveBeenCalledWith("slugger")
    })

    it("does not call onCriticalAgent when all agents are running (ok status)", async () => {
      const onCriticalAgent = vi.fn()
      const monitor = new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
        onCriticalAgent,
      })

      await monitor.runChecks()
      expect(onCriticalAgent).not.toHaveBeenCalled()
    })

    it("does not call onCriticalAgent for parked non-autostart or idle-unloaded agents", async () => {
      const onCriticalAgent = vi.fn()
      const alertSink = vi.fn(async () => undefined)
      const monitor = new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [
            { name: "slugger", status: "stopped", autoStart: false },
            { name: "sleeper", status: "stopped", autoStart: true, idleUnloaded: true },
            { name: "helper", status: "running", autoStart: true },
          ],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
        onCriticalAgent,
        alertSink,
      })

      const results = await monitor.runChecks()

      expect(results[0]).toEqual({
        name: "agent-processes",
        status: "ok",
        message: "all auto-start managed agents running; parked agents: slugger, sleeper",
      })
      expect(onCriticalAgent).not.toHaveBeenCalled()
      expect(alertSink).not.toHaveBeenCalled()
    })

    it("does not call onCriticalAgent for non-agent-process critical results like disk-space", async () => {
      const onCriticalAgent = vi.fn()
      const monitor = new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
        diskUsagePercent: () => 95,
        onCriticalAgent,
      })

      const results = await monitor.runChecks()
      // disk-space is critical but should NOT trigger onCriticalAgent
      expect(results.some((r) => r.name === "disk-space" && r.status === "critical")).toBe(true)
      expect(onCriticalAgent).not.toHaveBeenCalled()
    })

    it("works without onCriticalAgent provided (default no-op)", async () => {
      const monitor = new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [{ name: "slugger", status: "stopped" }],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
      })

      // Should not crash
      await expect(monitor.runChecks()).resolves.toBeDefined()
    })

    it("calls onCriticalAgent for each non-running agent when multiple are down", async () => {
      const onCriticalAgent = vi.fn()
      const monitor = new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [
            { name: "slugger", status: "stopped" },
            { name: "ouroboros", status: "stopped" },
            { name: "helper", status: "running" },
          ],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
        onCriticalAgent,
      })

      await monitor.runChecks()
      expect(onCriticalAgent).toHaveBeenCalledTimes(2)
      expect(onCriticalAgent).toHaveBeenCalledWith("slugger")
      expect(onCriticalAgent).toHaveBeenCalledWith("ouroboros")
    })

    it("reports a crashed agent but leaves its restart to the process manager's cooldown", async () => {
      const onCriticalAgent = vi.fn()
      const monitor = new HealthMonitor({
        processManager: { listAgentSnapshots: () => [{ name: "slugger", status: "crashed" }] },
        scheduler: { listJobs: () => [] },
        onCriticalAgent,
      })

      expect((await monitor.runChecks())[0]).toMatchObject({ name: "agent-processes", status: "critical" })
      expect(onCriticalAgent).not.toHaveBeenCalled()
    })

    it("does not crash when onCriticalAgent callback throws", async () => {
      const onCriticalAgent = vi.fn(() => {
        throw new Error("restart failed")
      })
      const monitor = new HealthMonitor({
        processManager: {
          listAgentSnapshots: () => [{ name: "slugger", status: "stopped" }],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
        onCriticalAgent,
      })

      // Should not throw, recovery is best-effort
      const results = await monitor.runChecks()
      expect(results[0]?.status).toBe("critical")
      expect(onCriticalAgent).toHaveBeenCalledWith("slugger")
    })
  })

  describe("sense probes", () => {
    function createBaseOptions() {
      return {
        processManager: {
          listAgentSnapshots: () => [{ name: "slugger", status: "running" }],
        },
        scheduler: {
          listJobs: () => [{ id: "daily", lastRun: "2026-01-01T00:00:00Z" }],
        },
      }
    }

    it("existing behavior is unchanged when no sense probes are configured", async () => {
      const monitor = new HealthMonitor(createBaseOptions())

      const results = await monitor.runChecks()
      expect(results).toEqual([
        { name: "agent-processes", status: "ok", message: "all managed agents running" },
        { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
        { name: "disk-space", status: "ok", message: "disk usage healthy (0%)" },
      ])
    })

    it("includes ok result for a probe that returns ok: true", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbes: [
          {
            name: "bluebubbles",
            check: async () => ({ ok: true }),
          },
        ],
      })

      const results = await monitor.runChecks()
      const probeResult = results.find((r) => r.name === "sense-probe:bluebubbles")
      expect(probeResult).toEqual({
        name: "sense-probe:bluebubbles",
        status: "ok",
        message: "bluebubbles healthy",
      })
    })

    it("includes critical result and calls alertSink for a probe that returns ok: false", async () => {
      const alertSink = vi.fn(async () => undefined)
      const onCriticalSense = vi.fn()
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        alertSink,
        onCriticalSense,
        senseProbes: [
          {
            name: "bluebubbles",
            managedName: "slugger:bluebubbles",
            check: async () => ({ ok: false, detail: "connection refused" }),
          },
        ],
      })

      const results = await monitor.runChecks()
      const probeResult = results.find((r) => r.name === "sense-probe:bluebubbles")
      expect(probeResult).toEqual({
        name: "sense-probe:bluebubbles",
        status: "critical",
        message: "bluebubbles failed: connection refused",
      })
      expect(alertSink).toHaveBeenCalledWith(
        "[critical] sense-probe:bluebubbles: bluebubbles failed: connection refused",
      )
      expect(onCriticalSense).toHaveBeenCalledWith("slugger:bluebubbles", "bluebubbles")
    })

    it("includes results from multiple probes", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbes: [
          {
            name: "bluebubbles",
            check: async () => ({ ok: true }),
          },
          {
            name: "teams",
            check: async () => ({ ok: false, detail: "timeout" }),
          },
        ],
      })

      const results = await monitor.runChecks()
      const bbResult = results.find((r) => r.name === "sense-probe:bluebubbles")
      const teamsResult = results.find((r) => r.name === "sense-probe:teams")
      expect(bbResult?.status).toBe("ok")
      expect(teamsResult?.status).toBe("critical")
    })

    it("includes probes discovered at check time", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbeProvider: () => [
          {
            name: "bluebubbles:slugger",
            check: async () => ({ ok: true }),
          },
        ],
      })

      const results = await monitor.runChecks()
      expect(results.find((r) => r.name === "sense-probe:bluebubbles:slugger")).toEqual({
        name: "sense-probe:bluebubbles:slugger",
        status: "ok",
        message: "bluebubbles:slugger healthy",
      })
    })

    it("keeps the daemon healthy when dynamic sense probe discovery fails", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbeProvider: () => {
          throw new Error("vault temporarily locked")
        },
      })

      const results = await monitor.runChecks()
      expect(results.find((r) => r.name === "sense-probes")).toEqual({
        name: "sense-probes",
        status: "warn",
        message: "sense probe discovery failed: vault temporarily locked",
      })
    })

    it("stringifies non-Error dynamic sense probe discovery failures", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbeProvider: () => {
          throw "vault unavailable"
        },
      })

      const results = await monitor.runChecks()
      expect(results.find((r) => r.name === "sense-probes")).toEqual({
        name: "sense-probes",
        status: "warn",
        message: "sense probe discovery failed: vault unavailable",
      })
    })

    it("treats a throwing probe as critical with error message as detail", async () => {
      const alertSink = vi.fn(async () => undefined)
      const onCriticalSense = vi.fn()
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        alertSink,
        onCriticalSense,
        senseProbes: [
          {
            name: "bluebubbles",
            managedName: "slugger:bluebubbles",
            check: async () => {
              throw new Error("ECONNREFUSED")
            },
          },
        ],
      })

      const results = await monitor.runChecks()
      const probeResult = results.find((r) => r.name === "sense-probe:bluebubbles")
      expect(probeResult).toEqual({
        name: "sense-probe:bluebubbles",
        status: "critical",
        message: "bluebubbles error: ECONNREFUSED",
      })
      expect(alertSink).toHaveBeenCalledWith(
        "[critical] sense-probe:bluebubbles: bluebubbles error: ECONNREFUSED",
      )
      expect(onCriticalSense).toHaveBeenCalledWith("slugger:bluebubbles", "bluebubbles")
    })

    it("does not restart a sense probe when no managed sense mapping is provided", async () => {
      const onCriticalSense = vi.fn()
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        onCriticalSense,
        senseProbes: [
          {
            name: "external-proof-only",
            check: async () => ({ ok: false, detail: "reverse path blocked" }),
          },
        ],
      })

      await monitor.runChecks()

      expect(onCriticalSense).not.toHaveBeenCalled()
    })

    it("uses a default no-op sense recovery callback when no handler is configured", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbes: [
          {
            name: "bluebubbles",
            managedName: "slugger:bluebubbles",
            check: async () => ({ ok: false, detail: "listener down" }),
          },
        ],
      })

      const results = await monitor.runChecks()

      expect(results.find((r) => r.name === "sense-probe:bluebubbles")).toEqual({
        name: "sense-probe:bluebubbles",
        status: "critical",
        message: "bluebubbles failed: listener down",
      })
    })

    it("uses 'unknown' when a failed probe omits detail", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbes: [
          {
            name: "bb",
            check: async () => ({ ok: false }),
          },
        ],
      })

      const results = await monitor.runChecks()
      const probeResult = results.find((r) => r.name === "sense-probe:bb")
      expect(probeResult).toEqual({
        name: "sense-probe:bb",
        status: "critical",
        message: "bb failed: unknown",
      })
    })

    it("handles non-Error thrown values from a probe", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbes: [
          {
            name: "bb",
            check: async () => {
              throw "string-error"
            },
          },
        ],
      })

      const results = await monitor.runChecks()
      const probeResult = results.find((r) => r.name === "sense-probe:bb")
      expect(probeResult).toEqual({
        name: "sense-probe:bb",
        status: "critical",
        message: "bb error: string-error",
      })
    })

    it("probe name appears prefixed with sense-probe: in result name field", async () => {
      const monitor = new HealthMonitor({
        ...createBaseOptions(),
        senseProbes: [
          {
            name: "my-custom-sense",
            check: async () => ({ ok: true }),
          },
        ],
      })

      const results = await monitor.runChecks()
      const probeResult = results.find((r) => r.name === "sense-probe:my-custom-sense")
      expect(probeResult).toBeDefined()
      expect(probeResult!.name).toBe("sense-probe:my-custom-sense")
    })
  })
})

describe("disk-space check on a large volume", () => {
  const GB = 1_000_000_000

  function diskResult(percent: number | null, freeBytes: number | null | undefined) {
    const monitor = new HealthMonitor({
      processManager: { listAgentSnapshots: () => [] },
      scheduler: { listJobs: () => [] },
      diskUsagePercent: () => percent,
      ...(freeBytes === undefined ? {} : { diskFreeBytes: () => freeBytes }),
    } as never)
    return monitor.runChecks().then((results) => results.find((result) => result.name === "disk-space"))
  }

  it("warns, not critical, at 91% used with 42 GB still free", async () => {
    expect(await diskResult(91, 42 * GB)).toEqual({ name: "disk-space", status: "warn", message: "disk usage high (91%, 42.0 GB free)" })
  })

  it("is critical once a nearly full disk has under 5 GB free", async () => {
    expect(await diskResult(99, 2.1 * GB)).toEqual({ name: "disk-space", status: "critical", message: "disk space critical (2.1 GB free, 99% used)" })
  })

  it("judges a 1 GB disk by how full it is", async () => {
    expect((await diskResult(70, 0.3 * GB))?.status).toBe("ok")
    expect((await diskResult(85, 0.15 * GB))?.status).toBe("warn")
    expect((await diskResult(93, 0.07 * GB))?.status).toBe("critical")
  })

  it("names free space when healthy", async () => {
    expect(await diskResult(40, 300 * GB)).toEqual({ name: "disk-space", status: "ok", message: "disk usage healthy (40%, 300.0 GB free)" })
  })

  it("falls back to the percent rule when free space can't be read", async () => {
    expect((await diskResult(95, null))?.status).toBe("critical")
    expect((await diskResult(95, undefined))?.status).toBe("critical")
  })
})

describe("readDiskFreeBytes", () => {
  it("is the bytes available to this user", () => {
    expect(readDiskFreeBytes("/bundles", () => ({ bavail: 10, bsize: 4096 }))).toBe(40960)
  })

  it("is null when the volume can't be read", () => {
    expect(readDiskFreeBytes("/missing", () => { throw new Error("ENOENT") })).toBeNull()
    expect(readDiskFreeBytes("/bundles", () => ({ bavail: -1, bsize: 4096 }))).toBeNull()
    expect(readDiskFreeBytes("/bundles", () => ({ bavail: 1, bsize: 0 }))).toBeNull()
  })

  it("reads the real volume", () => {
    expect(readDiskFreeBytes(process.cwd())).toBeGreaterThan(0)
  })
})

describe("HealthMonitor afterChecks", () => {
  const base = {
    processManager: { listAgentSnapshots: () => [{ name: "slugger", status: "running" }] },
    scheduler: { listJobs: () => [{ id: "daily-review", lastRun: "2026-03-07T00:00:00.000Z" }] },
  }

  it("hands each pass's results to afterChecks without waiting on it", async () => {
    let release: () => void = () => undefined
    const afterChecks = vi.fn(() => new Promise<void>((resolve) => { release = resolve }))
    const monitor = new HealthMonitor({ ...base, afterChecks })
    const results = await monitor.runChecks()
    await Promise.resolve()
    expect(afterChecks).toHaveBeenCalledWith(results)
    expect(afterChecks.mock.calls[0]![0]).not.toBe(results)
    release()
  })

  it("logs an afterChecks failure instead of failing the pass", async () => {
    const monitor = new HealthMonitor({ ...base, afterChecks: async () => { throw new Error("watcher broke") } })
    await expect(monitor.runChecks()).resolves.toHaveLength(3)
    const other = new HealthMonitor({ ...base, afterChecks: () => { throw "sync failure" } })
    await expect(other.runChecks()).resolves.toHaveLength(3)
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
})

describe("readDiskUsagePercent", () => {
  it("reports the share of the volume in use, as df does", () => {
    expect(readDiskUsagePercent("/bundles", () => ({ blocks: 242837545, bavail: 12904290 }))).toBe(95)
    expect(readDiskUsagePercent("/bundles", () => ({ blocks: 1000, bavail: 1000 }))).toBe(0)
  })

  it("returns null when the volume can't be read or its numbers make no sense", () => {
    expect(readDiskUsagePercent("/missing", () => { throw new Error("ENOENT") })).toBeNull()
    expect(readDiskUsagePercent("/bundles", () => ({ blocks: 0, bavail: 0 }))).toBeNull()
    expect(readDiskUsagePercent("/bundles", () => ({ blocks: 10, bavail: 11 }))).toBeNull()
    expect(readDiskUsagePercent("/bundles", () => ({ blocks: 10, bavail: -1 }))).toBeNull()
  })

  it("reads the real volume by default", () => {
    const percent = readDiskUsagePercent(process.cwd())
    expect(percent).not.toBeNull()
    expect(percent).toBeGreaterThanOrEqual(0)
    expect(percent).toBeLessThanOrEqual(100)
  })
})
