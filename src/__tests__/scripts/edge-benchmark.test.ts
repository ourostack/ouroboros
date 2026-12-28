import { describe, expect, it } from "vitest"
import { spawnSync } from "child_process"
import * as path from "path"

const script = path.resolve(__dirname, "../../../.github/scripts/edge-benchmark.cjs")
const bench = require(script)

describe("edge-benchmark", () => {
  it("parses run and report flags, numbers as numbers", () => {
    expect(bench.parseArgs(["run", "--tarball", "x.tgz", "--out", "o.json", "--idle-seconds", "7", "--memory-cap-mib", "1024"])).toMatchObject({
      command: "run",
      tarball: "x.tgz",
      out: "o.json",
      idleSeconds: 7,
      runs: 5,
      memoryCapMib: "1024",
    })
    expect(() => bench.parseArgs(["run", "--out"])).toThrow("--out needs a value")
    expect(() => bench.parseArgs(["run", "stray"])).toThrow("unexpected argument")
  })

  it("takes the median of finite values", () => {
    expect(bench.median([5, 1, 3])).toBe(3)
    expect(bench.median([4, 1, 3, 2])).toBe(3)
    expect(bench.median([Number.NaN])).toBeNull()
  })

  it("takes the lowest finite value", () => {
    expect(bench.lowest([5, 1, 3])).toBe(1)
    expect(bench.lowest([null, 4])).toBe(4)
    expect(bench.lowest([null, null])).toBeNull()
  })

  it("keeps every idle reading and refuses one from a process that had exited", () => {
    const alive = { processes: 1, rssKb: 68_000, pssKb: 44_000, anonKb: 21_000 }
    const high = { processes: 1, rssKb: 75_000, pssKb: 51_000, anonKb: 28_000 }
    expect(bench.idleMemory("a daemon", [high, alive, high], "linux")).toMatchObject({ idleRssKb: 68_000, idlePssKb: 44_000, idleAnonKb: 21_000, idleTakes: [{ rssKb: 75_000 }, { rssKb: 68_000 }, { rssKb: 75_000 }] })
    const gone = { processes: 0, rssKb: 0, pssKb: 0, anonKb: 0 }
    expect(() => bench.idleMemory("a daemon", [alive, gone, alive], "linux")).toThrow("incomplete idle memory for a daemon, reading 2")
    expect(bench.idleMemory("a daemon", [{ ...alive, pssKb: null }], "darwin").idlePssKb).toBeNull()
  })

  it("reads ps output and walks a process tree, root first", () => {
    const table = bench.parsePsTable([
      "  10     1  1000 /usr/bin/node /x/dist/heart/daemon/daemon-entry.js --socket /tmp/s",
      "  11    10  2000 /usr/bin/node /x/dist/heart/agent-entry.js --agent a",
      "  12    11   300 /usr/bin/git status",
      "  13     1   400 /usr/bin/other",
      "garbage",
    ].join("\n"))
    expect(table.size).toBe(4)
    expect(bench.treePids(table, 10)).toEqual([10, 11, 12])
    expect(bench.treePids(table, 99)).toEqual([])
    expect(bench.processRole(table.get(11).args)).toBe("agent-entry.js")
    expect(bench.processRole(table.get(12).args)).toBe("git")
  })

  it("reads kB fields from /proc text", () => {
    const text = "Rss:    1234 kB\nPss:     567 kB\nRssAnon:\t 89 kB\n"
    expect(bench.procField(text, "Pss")).toBe(567)
    expect(bench.procField(text, "RssAnon")).toBe(89)
    expect(bench.procField(text, "Swap")).toBeNull()
  })

  it("keeps each pid's latest snapshot, optionally of one kind", () => {
    const lines = [
      JSON.stringify({ pid: 1, when: "t5", modules: 10 }),
      JSON.stringify({ pid: 1, when: "exit", modules: 12 }),
      "not json",
      JSON.stringify({ pid: 2, when: "t5", modules: 7 }),
      "",
    ]
    expect(bench.latestSnapshots(lines).map((r: { modules: number }) => r.modules)).toEqual([12, 7])
    expect(bench.latestSnapshots(lines, "exit").map((r: { pid: number }) => r.pid)).toEqual([1])
  })

  it("lists the heaviest packages first", () => {
    expect(bench.topPackages({ a: 1, stripe: 185, openai: 115, b: 1 }, 3)).toEqual([
      { name: "stripe", modules: 185 },
      { name: "openai", modules: 115 },
      { name: "a", modules: 1 },
    ])
    expect(bench.topPackages(undefined)).toEqual([])
  })

  it("formats values by unit", () => {
    expect(bench.formatValue(null, "ms")).toBe("—")
    expect(bench.formatValue(2 * 1024 * 1024, "bytes")).toBe("2.0 MiB")
    expect(bench.formatValue(10240, "kB")).toBe("10.0 MiB")
    expect(bench.formatValue(950, "ms")).toBe("950 ms")
    expect(bench.formatValue(12_345, "ms")).toBe("12.3 s")
    expect(bench.formatValue(42, "count")).toBe("42")
  })

  it("compares a run with its baseline and marks what moved", () => {
    const baseline = { cli: { modules: 1483, wallMs: 1000 }, daemon: { idleRssKb: 100_000 } }
    const current = {
      host: { platform: "linux", arch: "arm64", node: "22.23.4", cpus: 4, cpuModel: "A53", totalMemBytes: 1024 ** 3, memoryCapMiB: 1024 },
      package: { version: "0.1.0-alpha.998", source: "packed" },
      cli: { modules: 400, wallMs: 1000, topPackages: [{ name: "(own)", modules: 380 }] },
      daemon: { idleRssKb: 110_000, topPackages: [{ name: "(own)", modules: 181 }, { name: "semver", modules: 11 }] },
      stack: { roles: [{ role: "daemon-entry.js", modules: 355, topPackages: [{ name: "openai", modules: 115 }] }, { role: "agent-entry.js", modules: 21 }] },
      turn: { moduleRoles: [{ role: "agent-entry.js", modules: 600, topPackages: [{ name: "@anthropic-ai/sdk", modules: 52 }] }] },
      errors: ["stack: boom"],
    }
    const rows = bench.compare(current, baseline)
    const row = (key: string) => rows.find((r: { key: string }) => r.key === key)
    expect(row("cli.modules").delta).toBeCloseTo(400 / 1483 - 1)
    expect(row("daemon.idleRssKb").delta).toBeCloseTo(0.1)
    expect(row("turn.settledMs").current).toBeNull()

    const markdown = bench.renderReport(current, baseline, "main (run 1)")
    expect(markdown).toContain("linux-arm64, 1024 MiB memory cap")
    expect(markdown).toContain("Compared with main (run 1).")
    expect(markdown).toMatch(/modules loaded \| 400 \| 1483 \| \*\*-73\.0%\*\* 🟢/)
    expect(markdown).toContain("+10.0% 🔺")
    expect(markdown).toContain("±0%")
    expect(markdown).toContain("- `ouro --version`: (own) 380")
    expect(markdown).toContain("- the agentless daemon: (own) 181 · semver 11")
    expect(markdown).toContain("- the one-agent stack's daemon-entry.js (idle): openai 115")
    expect(markdown).not.toContain("agent-entry.js (idle)")
    expect(markdown).toContain("- agent-entry.js after the turn: @anthropic-ai/sdk 52")
    expect(markdown).toContain("- stack: boom")
    expect(bench.renderReport({ host: {} }, null)).toContain("No baseline yet.")
  })

  it("names every metric once, lower is better", () => {
    const keys = bench.METRICS.map((metric: string[]) => metric[0])
    expect(new Set(keys).size).toBe(keys.length)
    expect(bench.metricValue({ a: { b: 3 } }, "a.b")).toBe(3)
    expect(bench.metricValue({ a: { b: "3" } }, "a.b")).toBeNull()
  })
})

describe("edge-benchmark ratchet", () => {
  const linuxArm = { platform: "linux", arch: "arm64" }
  const run = (host: Record<string, string>, values: Record<string, Record<string, number>>) => ({ host, ...values })

  it("lets turn peak processes read one over a baseline of 4 but not two", () => {
    const baseline = run(linuxArm, { turn: { peakProcesses: 4 } })
    expect(bench.ratchetViolations(run(linuxArm, { turn: { peakProcesses: 5 } }), baseline)).toEqual([])
    expect(bench.ratchetViolations(run(linuxArm, { turn: { peakProcesses: 6 } }), baseline).map((row: { key: string }) => row.key)).toEqual(["turn.peakProcesses"])
  })

  it("gates counts everywhere, Linux memory, and timings only on linux-arm64", () => {
    expect(bench.ratchetLimit("install.packages", { platform: "darwin" })).toBe(0)
    expect(bench.ratchetLimit("cli.modules", { platform: "darwin" })).toBe(0.01)
    expect(bench.ratchetLimit("install.bytes", { platform: "darwin" })).toBe(0.02)
    expect(bench.ratchetLimit("turn.peakProcesses", linuxArm)).toBe(0.25)
    expect(bench.ratchetLimit("stack.processes", linuxArm)).toBe(0)
    expect(bench.ratchetLimit("turn.peakProcesses", { platform: "darwin" })).toBeNull()
    expect(bench.ratchetLimit("daemon.idleRssKb", { platform: "linux", arch: "x64" })).toBe(0.05)
    expect(bench.ratchetLimit("turn.peakPssKb", linuxArm)).toBe(0.2)
    expect(bench.ratchetLimit("turn.peakRssKb", { platform: "darwin" })).toBeNull()
    expect(bench.ratchetLimit("daemon.idleRssKb", { platform: "darwin", arch: "arm64" })).toBeNull()
    expect(bench.ratchetLimit("cli.wallMs", linuxArm)).toBe(0.25)
    expect(bench.ratchetLimit("cli.wallMs", { platform: "linux", arch: "x64" })).toBeNull()
    expect(bench.ratchetLimit("install.files", linuxArm)).toBeNull()
    expect(bench.ratchetLimit("cli.wallMs", undefined)).toBeNull()
  })

  it("flags only what got worse beyond its allowance", () => {
    const baseline = run(linuxArm, { install: { packages: 44 }, daemon: { idleRssKb: 90_000 }, cli: { wallMs: 460, modules: 900 }, stack: { vaultCalls: 0 } })
    const current = run(linuxArm, { install: { packages: 45 }, daemon: { idleRssKb: 92_000 }, cli: { wallMs: 600, modules: 905 }, stack: { vaultCalls: 1 } })
    expect(bench.ratchetViolations(current, baseline).map((row: { key: string }) => row.key)).toEqual(["install.packages", "cli.wallMs", "stack.vaultCalls"])
    expect(bench.ratchetViolations(current, null)).toEqual([])
    expect(bench.ratchetViolations(run(linuxArm, {}), baseline)).toEqual([])
  })

  it("explains a hold, a regression and an accepted regression", () => {
    expect(bench.renderRatchet([], undefined)).toContain("Ratchet: holds.")
    const rows = [
      { label: "install packages", unit: "count", baseline: 44, current: 45, limit: 0 },
      { label: "daemon idle RSS", unit: "kB", baseline: 90_000, current: 95_000, limit: 0.03 },
    ]
    const failing = bench.renderRatchet(rows, undefined)
    expect(failing).toContain("**Ratchet: 2 regressions.**")
    expect(failing).toContain("- install packages: 44 → 45 (allowed no increase)")
    expect(failing).toContain("- daemon idle RSS: 87.9 MiB → 92.8 MiB (allowed +3%)")
    expect(bench.renderRatchet(rows.slice(0, 1), "label edge-benchmark-regression-accepted")).toContain("**Ratchet: 1 regression accepted** (label edge-benchmark-regression-accepted).")
  })

  it("holds a run to the median of several main runs, so one fast main run is not the bar", () => {
    const fs = require("fs") as typeof import("fs")
    const os = require("os") as typeof import("os")
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "edge-median-"))
    try {
      expect(bench.readBaseline(undefined)).toBeNull()
      expect(bench.readBaseline(path.join(dir, "missing"))).toBeNull()
      expect(bench.readBaseline(dir)).toBeNull()
      expect(bench.medianBaseline([])).toEqual({ host: undefined })
      const wallTimes = [96, 170, 173, 174, 168]
      wallTimes.forEach((wallMs, index) => {
        fs.mkdirSync(path.join(dir, `run-${index}`))
        fs.writeFileSync(path.join(dir, `run-${index}`, "edge-benchmark.json"), JSON.stringify(run(linuxArm, { cli: { wallMs }, install: { packages: 44 } })))
      })
      const baseline = bench.readBaseline(dir)
      expect(baseline.cli.wallMs).toBe(170)
      expect(baseline.install.packages).toBe(44)
      expect(baseline.host).toEqual(linuxArm)
      fs.writeFileSync(path.join(dir, "failed.json"), JSON.stringify({ errors: ["cli: failed"] }))
      expect(bench.readBaseline(dir).errors).toEqual(["cli: failed"])
      expect(bench.ratchetViolations(run(linuxArm, { cli: { wallMs: 175 } }), baseline)).toEqual([])
      expect(bench.ratchetViolations(run(linuxArm, { cli: { wallMs: 300 } }), baseline).map((row: { key: string }) => row.key)).toEqual(["cli.wallMs"])
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it("fails the report on an unaccepted regression only when gating", () => {
    const fs = require("fs") as typeof import("fs")
    const os = require("os") as typeof import("os")
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "edge-ratchet-"))
    const write = (name: string, value: unknown) => { fs.writeFileSync(path.join(dir, name), JSON.stringify(value)); return path.join(dir, name) }
    const baseline = write("base.json", run(linuxArm, { install: { packages: 44 } }))
    const current = write("cur.json", run(linuxArm, { install: { packages: 45 } }))
    const summary = path.join(dir, "summary.md")
    const stdout = process.stdout.write
    process.stdout.write = (() => true) as typeof process.stdout.write
    const exitCode = process.exitCode
    try {
      process.exitCode = 0
      bench.report({ current, baseline })
      expect(process.exitCode).toBe(0)
      bench.report({ current, baseline, gate: "on", summary })
      expect(process.exitCode).toBe(1)
      expect(fs.readFileSync(summary, "utf8")).toContain("Ratchet: 1 regression.")
      process.exitCode = 0
      bench.report({ current, baseline, gate: "on", accepted: "label edge-benchmark-regression-accepted" })
      expect(process.exitCode).toBe(0)
    } finally {
      process.stdout.write = stdout
      process.exitCode = exitCode
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  it("never accepts an incomplete comparison, but still reports a standalone run", () => {
    const fs = require("fs") as typeof import("fs")
    const os = require("os") as typeof import("os")
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "edge-report-"))
    const write = (name: string, data: unknown) => {
      const file = path.join(dir, name)
      fs.writeFileSync(file, JSON.stringify(data))
      return file
    }
    const complete = run(linuxArm, { cli: { wallMs: 190, modules: 500 } })
    const good = write("good.json", complete)
    const partial = write("partial.json", run(linuxArm, { cli: { modules: 500 } }))
    const failed = write("failed.json", { ...complete, errors: ["stack: failed to start"] })
    const empty = write("empty.json", run(linuxArm, {}))
    const report = (...args: string[]) => spawnSync(process.execPath, [script, "report", ...args], { encoding: "utf8" })
    try {
      const standalone = report("--current", good)
      expect(standalone.status).toBe(0)
      expect(standalone.stdout).toContain("No baseline yet.")
      expect(standalone.stdout).not.toContain("Ratchet:")
      for (const [current, baseline, reason] of [
        [good, path.join(dir, "missing.json"), "baseline"],
        [empty, empty, "metrics"],
        [good, partial, "wall time"],
        [partial, good, "wall time"],
        [failed, good, "stack: failed to start"],
        [good, failed, "stack: failed to start"],
      ]) {
        const result = report("--current", current, "--baseline", baseline, "--gate", "on", "--accepted", "label")
        expect(result.status, reason).toBe(1)
        expect(result.stdout).toContain(reason)
        expect(result.stdout).not.toContain("Ratchet: holds")
      }
      const hold = report("--current", good, "--baseline", good, "--gate", "on")
      expect(hold.status).toBe(0)
      expect(hold.stdout).toContain("Ratchet: holds")
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })
})

describe("edge-benchmark same-runner baseline", () => {
  const fs = require("fs") as typeof import("fs")
  const os = require("os") as typeof import("os")
  const linuxArm = { platform: "linux", arch: "arm64" }

  it("skips measurement only for changes to nothing the package is made from", () => {
    const engine = "engine/crates/core/src/lib.rs\0engine/tests/fixture.json\0"
    const note = "changes/fix.md\0"
    expect(bench.nothingPacked(2, engine)).toBe(true)
    expect(bench.nothingPacked(3, note + engine)).toBe(true)
    expect(bench.nothingPacked(4, `${note}${engine}docs/architecture/rust-v2-architecture.md\0`)).toBe(true)
    expect(bench.nothingPacked(1, note)).toBe(true)
    expect(bench.nothingPacked(2, `${note}.github/workflows/ffmpeg.yml\0`)).toBe(true)
    for (const other of ["src/heart/daemon/ouro-entry.ts", ".github/scripts/edge-benchmark.cjs", ".github/workflows/edge-benchmark.yml", "changes/README.md", "changes/sub/file.md"]) {
      expect(bench.nothingPacked(4, `${note}${engine}${other}\0`)).toBe(false)
    }
  })

  it("keeps measurement on missing or partial diffs, even if all visible paths are under engine", () => {
    expect(bench.nothingPacked(0, "")).toBe(false)
    expect(bench.nothingPacked(undefined, "engine/lib.rs\0")).toBe(false)
    expect(bench.nothingPacked(2, "engine/lib.rs\0")).toBe(false)
    expect(bench.nothingPacked(1, "engine/lib")).toBe(false)
  })

  /** A package root whose `ouro --version` busy-waits `delayMs`, then logs its name, standing in for a built harness. */
  const fakeRoot = (dir: string, name: string, delayMs: number, log: string) => {
    const root = path.join(dir, name)
    fs.mkdirSync(path.join(root, "dist", "heart", "daemon"), { recursive: true })
    fs.writeFileSync(path.join(root, "dist", "heart", "daemon", "ouro-entry.js"),
      `const end = Date.now() + ${delayMs}\nwhile (Date.now() < end) {}\nrequire("fs").appendFileSync(${JSON.stringify(log)}, ${JSON.stringify(name)} + "\\n")\nconsole.log("0.0.0")\n`)
    return root
  }

  it("refuses a socket path too long for macOS, instead of waiting two minutes for a socket that can't open", () => {
    // A macOS runner's temp dir is 57 characters; a side's name in the work dir pushed a take's socket to 108 (run 45222427891).
    const macTmp = "/private/var/folders/9d/l02zfgrs7c16twd3wbpdmhkc0000gn/T"
    expect(bench.unixSocketPath(`${macTmp}/ouro-edge-NxAnQk/daemon-take-1`)).toBe(`${macTmp}/ouro-edge-NxAnQk/daemon-take-1/daemon.sock`)
    expect(() => bench.unixSocketPath(`${macTmp}/ouro-edge-baseline-NxAnQk/daemon-take-1`)).toThrow("socket path is 108 bytes")
  })

  it("alternates which side goes first, round by round", () => {
    expect(bench.interleaveOrder(0, 2)).toEqual([0, 1])
    expect(bench.interleaveOrder(1, 2)).toEqual([1, 0])
    expect(bench.interleaveOrder(2, 2)).toEqual([0, 1])
    expect(bench.interleaveOrder(1, 1)).toEqual([0])
  })

  it("keeps two noisy stack starts of three from failing the ratchet, but flags sustained growth above 5%", async () => {
    const sides = ["base", "head"].map((root) => ({ name: root, root, workDir: `/${root}`, result: { host: linuxArm } }))
    const compare = async (head: [number, number][]) => {
      const starts: string[] = []
      const homes = new Set<string>()
      const turns: string[] = []
      let index = 0
      const [baseline, current] = await bench.measureStacks(sides, {}, async (root: string, dir: string, _options: object, withTurn: boolean) => {
        starts.push(root)
        homes.add(dir)
        const [rssKb, pssKb] = root === "base" ? [68_000, 44_000] : head[index++]
        const idle = { processes: 1, rssKb, pssKb }
        if (!withTurn) return { idle }
        turns.push(root)
        return { idle, stack: { processes: 1, modules: 207 }, turn: { modelRequests: 1 } }
      })
      expect(starts).toEqual(["base", "head", "head", "base", "base", "head"])
      expect(homes.size).toBe(6)
      expect(turns).toEqual(["base", "head"])
      expect(current.stack.idleTakes.map(({ rssKb, pssKb }: { rssKb: number, pssKb: number }) => [rssKb, pssKb])).toEqual(head)
      expect(current.stack.baselineIdleTakes).toEqual(baseline.stack.idleTakes)
      expect(bench.medianBaseline([current]).stack.idleRssKb).toBe(current.stack.idleRssKb)
      expect(current).toMatchObject({ stack: { processes: 1, modules: 207 }, turn: { modelRequests: 1 } })
      return bench.ratchetViolations({ host: linuxArm, ...current }, { host: linuxArm, ...baseline }).map((row: { key: string }) => row.key)
    }
    expect(await compare([[76_188, 52_360], [77_000, 53_000], [68_100, 44_100]])).toEqual([])
    expect(await compare([[76_188, 52_360], [71_401, 46_201], [71_401, 46_201]])).toEqual(["stack.idleRssKb", "stack.idlePssKb"])
  })

  it("counts the lowest daemon reading of each build, keeps them all, and still catches real growth", async () => {
    const measure = async (head: number[], base = [68_000, 68_100, 75_000]) => {
      const left: Record<string, number[]> = { base: [...base], head: [...head] }
      const ready = [900, 200, 210, 220, 230]
      const parts = await bench.measureDaemon(["base", "head"], ["/base", "/head"], 0, async (root: string) => {
        const rssKb = left[root].shift()!
        return { firstMs: 200, memory: { processes: rssKb ? 1 : 0, rssKb, pssKb: rssKb - 24_000, anonKb: 21_000 }, snapshot: { modules: 207, byPackage: {} } }
      }, async () => ready.shift())
      const [baseline, current] = parts
      expect(current.idleTakes.map((take: { rssKb: number }) => take.rssKb)).toEqual(head)
      expect(current.baselineIdleTakes).toEqual(baseline.idleTakes)
      expect(baseline).not.toHaveProperty("baselineIdleTakes")
      expect(current).toMatchObject({ readyMs: 220, processes: 1, modules: 207 })
      return bench.ratchetViolations({ host: linuxArm, daemon: current }, { host: linuxArm, daemon: baseline }).map((row: { key: string }) => row.key)
    }
    expect(await measure([77_480, 78_332, 68_000])).toEqual([])
    expect(await measure([77_480, 72_000, 72_100])).toEqual(["daemon.idleRssKb", "daemon.idlePssKb"])
    await expect(measure([68_000, 68_000, 0])).rejects.toThrow("incomplete idle memory for current daemon, reading 3")
  })

  it("fails rather than choosing between readings with different numbers of processes", async () => {
    const reading = (processes: number) => ({ processes, rssKb: processes * 70_000, pssKb: processes * 46_000 })
    const said = (name: string, counts: number[]) => `the idle readings of ${name} found different numbers of processes: ${counts.join(", ")}`
    for (const counts of [[1, 2, 2], [2, 1, 1], [1, 1, 2]]) {
      for (const [side, name] of [["base", "baseline"], ["head", "current"]]) {
        const sides = [["base", "baseline"], ["head", "current"]].map(([root, name]) => ({ name, root, workDir: `/${root}`, result: { host: linuxArm } }))
        const left = [...counts]
        const stack = bench.measureStacks(sides, {}, async (root: string) => ({ idle: reading(root === side ? left.shift()! : 1), stack: {}, turn: {} }))
        await expect(stack).rejects.toThrow(said(`${name} stack`, counts))
      }
      expect(() => bench.idleMemory("current daemon", counts.map(reading), "linux")).toThrow(said("current daemon", counts))
      expect(bench.idleMemory("current daemon", counts.map(reading), "darwin").processes).toBe(counts[0])
    }
  })

  it("flags a small extra daemon process", () => {
    const daemon = (processes: number, rssKb: number) => ({ host: linuxArm, daemon: { processes, idleRssKb: rssKb } })
    expect(bench.ratchetViolations(daemon(2, 69_500), daemon(1, 68_000)).map((row: { key: string }) => row.key)).toEqual(["daemon.processes"])
  })

  it("fails the stack scenario rather than taking a partial Linux reading", async () => {
    const side = { name: "current", root: "head", workDir: "/head", result: { host: linuxArm } }
    const take = async () => ({ idle: { processes: 1, rssKb: 68_000, pssKb: null } })
    await expect(bench.measureStacks([side], {}, take)).rejects.toThrow(/idle memory for current stack, reading 1/)
  })

  it("measures the baseline beside the change when given one, and needs an output for each", () => {
    expect(bench.runSides({ tarball: "head.tgz", out: "head.json" })).toEqual([{ name: "current", tarball: "head.tgz", root: undefined, out: "head.json" }])
    expect(bench.runSides({ tarball: "head.tgz", out: "head.json", baselineTarball: "base.tgz", baselineOut: "base.json" })).toEqual([
      { name: "baseline", tarball: "base.tgz", root: undefined, out: "base.json" },
      { name: "current", tarball: "head.tgz", root: undefined, out: "head.json" },
    ])
    expect(bench.parseArgs(["run", "--root", ".", "--out", "o.json", "--baseline-root", "../main", "--baseline-out", "b.json"])).toMatchObject({ baselineRoot: "../main", baselineOut: "b.json" })
    expect(() => bench.runSides({ tarball: "head.tgz" })).toThrow("--out is required")
    expect(() => bench.runSides({ tarball: "head.tgz", root: ".", out: "o.json" })).toThrow("give exactly one of --tarball or --root")
    expect(() => bench.runSides({ tarball: "head.tgz", out: "o.json", baselineTarball: "base.tgz" })).toThrow("--baseline-out is required")
    expect(() => bench.runSides({ tarball: "head.tgz", out: "o.json", baselineOut: "b.json" })).toThrow("give exactly one of --baseline-tarball or --baseline-root")
  })

  it("interleaves the two builds' `ouro --version` runs and catches a real slowdown", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "edge-sides-"))
    try {
      const log = path.join(dir, "order.log")
      const base = fakeRoot(dir, "base", 100, log)
      const slow = fakeRoot(dir, "head", 400, log)
      const workDirs = ["base-work", "head-work"].map((name) => { fs.mkdirSync(path.join(dir, name)); return path.join(dir, name) })
      const [baseline, current] = await bench.measureCli([base, slow], workDirs, 4)
      expect(fs.readFileSync(log, "utf8").trim().split("\n")).toEqual(["base", "head", "head", "base", "base", "head", "head", "base"])
      expect(baseline.wallMsRuns).toHaveLength(4)
      expect(current.wallMsRuns).toHaveLength(4)
      const violations = bench.ratchetViolations({ host: linuxArm, cli: current }, { host: linuxArm, cli: baseline })
      expect(violations.map((row: { key: string }) => row.key)).toEqual(["cli.wallMs"])
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })
})

describe("time-to-socket resolution", () => {
  it("looks for the socket often enough that one look is well inside the 25% ratchet on a ~150 ms start", () => {
    const limit = bench.ratchetLimit("daemon.readyMs", { platform: "linux", arch: "arm64" })
    expect(bench.SOCKET_POLL_MS / 150).toBeLessThan(limit / 2)
  })
})
