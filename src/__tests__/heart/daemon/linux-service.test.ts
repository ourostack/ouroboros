import { execFileSync } from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { beforeEach, describe, expect, it, vi } from "vitest"

const nerves = vi.hoisted(() => ({ emit: vi.fn() }))
vi.mock("../../../nerves/runtime", () => ({ emitNervesEvent: nerves.emit }))

import {
  defaultAlertFile,
  defaultServicePath,
  generateSysvInitScript,
  generateSystemdUnit,
  installLinuxService,
  parseMaxOldSpaceMb,
  parseMaxOldSpaceMbFromNodeOptions,
  parseWorkerIdleMinutes,
  readServiceRecord,
  resolveDaemonWorkerLimits,
  serviceRecordPath,
  shellQuote,
  startLinuxService,
  uninstallLinuxService,
  type LinuxServiceDeps,
} from "../../../heart/daemon/linux-service"

const OPTIONS = {
  nodePath: "/opt/node/bin/node",
  entryPath: "/root/.ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/heart/daemon/daemon-entry.js",
  socketPath: "/tmp/ouroboros-daemon.sock",
  homeDir: "/userdata/ouro",
  ouroCliHome: "/userdata/ouro/.ouro-cli",
  envPath: "/opt/node/bin:/usr/bin:/bin",
}

function fakeDeps(isRoot: boolean) {
  const files = new Map<string, { content: string; mode: number }>()
  const runs: Array<[string, string[]]> = []
  const deps: LinuxServiceDeps & { files: typeof files; runs: typeof runs } = {
    files,
    runs,
    writeFile: (filePath, content, mode) => { files.set(filePath, { content, mode }) },
    readFile: (filePath) => {
      const file = files.get(filePath)
      if (!file) throw new Error(`ENOENT ${filePath}`)
      return file.content
    },
    removeFile: (filePath) => { files.delete(filePath) },
    existsFile: (filePath) => files.has(filePath),
    mkdirp: () => undefined,
    run: (file, args) => { runs.push([file, args]) },
    isRoot,
  }
  return deps
}

describe("linux service", () => {
  beforeEach(() => nerves.emit.mockClear())

  it("quotes for POSIX sh, including single quotes", () => {
    expect(shellQuote("/a b/c")).toBe("'/a b/c'")
    expect(shellQuote("it's")).toBe(`'it'"'"'s'`)
  })

  it("picks the conventional path per init system and user", () => {
    expect(defaultServicePath("sysv", "/home/a", true)).toBe("/etc/init.d/S99ouro")
    expect(defaultServicePath("systemd", "/home/a", true)).toBe("/etc/systemd/system/ouro.service")
    expect(defaultServicePath("systemd", "/home/a", false)).toBe("/home/a/.config/systemd/user/ouro.service")
  })

  it("writes an init script that runs the daemon in the foreground and respawns it only after a failure", () => {
    const script = generateSysvInitScript(OPTIONS)
    expect(script.startsWith("#!/bin/sh\n")).toBe(true)
    expect(script).toContain(`NODE='/opt/node/bin/node'`)
    expect(script).toContain(`SOCKET='/tmp/ouroboros-daemon.sock'`)
    expect(script).toContain(`OURO_HOME='/userdata/ouro'`)
    expect(script).toContain(`PATH='/opt/node/bin:/usr/bin:/bin'`)
    expect(script).toContain(`PIDFILE='/userdata/ouro/.ouro-cli/service.pid'`)
    expect(script).toContain(`HOME="$OURO_HOME" exec "$NODE" \${MAX_OLD_SPACE_MB:+--max-old-space-size=$MAX_OLD_SPACE_MB} "$ENTRY" --socket "$SOCKET" \${WORKER_IDLE_MINUTES:+--worker-idle-minutes=$WORKER_IDLE_MINUTES}`)
    expect(script).toContain(`[ "$code" -eq 0 ] && break`)
    expect(script).toContain(`ALERT_FILE='/userdata/ouro/.ouro-cli/service-alert.log'`)
    expect(script).toContain("MIN_MEM_AVAILABLE_KB=0\n")
    expect(script).toContain("MAX_OLD_SPACE_MB=\n")
    expect(script).toContain("OOM_SCORE_ADJ=\n")
    expect(script).toContain("WORKER_IDLE_MINUTES=\n")
    expect(script).toContain("  delay=5\n")
    expect(script).toContain(`[ "$delay" -gt 600 ] && delay=600`)
    expect(script).toContain(`[ $((now - started)) -ge 600 ] && delay=5`)
    expect(script).toContain(`if [ "$count" -ge 5 ]; then`)
    expect(script).toContain(`echo "$OOM_SCORE_ADJ" >/proc/self/oom_score_adj`)
    for (const verb of ["start)", "stop)", "restart)", "status)"]) expect(script).toContain(verb)
    expect(generateSysvInitScript({ ...OPTIONS, envPath: undefined })).not.toContain("export PATH")
  })

  it("rotates the daemon's stdout log in place once it passes its cap, keeping one older copy", () => {
    const script = generateSysvInitScript(OPTIONS)
    const rotate = /rotate_log\(\) \{\n[\s\S]*?\n\}\n/u.exec(script)![0]
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-rotate-"))
    try {
      const log = path.join(dir, "ouro-daemon-stdout.log")
      const run = () => execFileSync("sh", ["-c", `LOG_DIR='${dir}'\n${rotate}\nrotate_log`])
      fs.writeFileSync(log, "x".repeat(1024))
      run()
      expect(fs.existsSync(`${log}.1`)).toBe(false)
      fs.writeFileSync(log, "y".repeat(5 * 1024 * 1024 + 1))
      run()
      expect(fs.statSync(log).size).toBe(0)
      expect(fs.statSync(`${log}.1`).size).toBe(5 * 1024 * 1024 + 1)
      fs.rmSync(log)
      run()
      expect(fs.existsSync(log)).toBe(false)
      const scriptFile = path.join(dir, "S99ouro")
      fs.writeFileSync(scriptFile, script)
      execFileSync("sh", ["-n", scriptFile])
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
    expect(script).toContain("while sleep 300; do rotate_log; done")
  })

  it("bakes the supervision settings into the init script", () => {
    const script = generateSysvInitScript({
      ...OPTIONS,
      supervision: { minMemAvailableMb: 250, maxOldSpaceMb: 160, oomScoreAdj: 900, alertFile: "/var/log/ouro alert", workerIdleMinutes: 10 },
    })
    expect(script).toContain("MIN_MEM_AVAILABLE_KB=256000\n")
    expect(script).toContain("MAX_OLD_SPACE_MB=160\n")
    expect(script).toContain("OOM_SCORE_ADJ=900\n")
    expect(script).toContain("WORKER_IDLE_MINUTES=10\n")
    expect(script).toContain(`ALERT_FILE='/var/log/ouro alert'`)
    expect(defaultAlertFile("/h/.ouro-cli")).toBe("/h/.ouro-cli/service-alert.log")
  })

  it("maps the supervision settings onto systemd's own", () => {
    const unit = generateSystemdUnit({ ...OPTIONS, supervision: { maxOldSpaceMb: 160, oomScoreAdj: 900, minMemAvailableMb: 250, workerIdleMinutes: 15 } }, false)
    expect(unit).toContain(`ExecStart="/opt/node/bin/node" --max-old-space-size=160 "${OPTIONS.entryPath}" --socket "/tmp/ouroboros-daemon.sock" --worker-idle-minutes=15`)
    expect(unit).toContain("OOMScoreAdjust=900")
    expect(unit).toContain("StartLimitIntervalSec=600\nStartLimitBurst=5")
    expect(unit).toContain("RestartSec=5\nRestartSteps=7\nRestartMaxDelaySec=600")
    expect(generateSystemdUnit({ ...OPTIONS, supervision: { oomScoreAdj: 0 } }, false)).toContain("OOMScoreAdjust=0")
    expect(generateSystemdUnit(OPTIONS, false)).not.toContain("OOMScoreAdjust")
  })

  it("persists normalized supervision settings in service.json and parses daemon worker limits", () => {
    const deps = fakeDeps(true)
    const installed = installLinuxService(deps, {
      ...OPTIONS,
      supervision: { minMemAvailableMb: 250, maxOldSpaceMb: 160, oomScoreAdj: 900, alertFile: "/var/log/alert.log", workerIdleMinutes: 10 },
    }, { init: "sysv" })
    expect(installed.record.supervision).toEqual({
      minMemAvailableMb: 250,
      maxOldSpaceMb: 160,
      oomScoreAdj: 900,
      alertFile: "/var/log/alert.log",
      workerIdleMinutes: 10,
    })
    expect(readServiceRecord(deps, OPTIONS.ouroCliHome)).toEqual(installed.record)

    // Non-object or empty/invalid supervision payloads in service.json are ignored safely.
    deps.writeFile(serviceRecordPath(OPTIONS.ouroCliHome), JSON.stringify({
      schemaVersion: 1,
      init: "sysv",
      path: "/etc/init.d/S99ouro",
      socketPath: OPTIONS.socketPath,
      supervision: { maxOldSpaceMb: 0, oomScoreAdj: 2000, alertFile: "   ", workerIdleMinutes: -5 },
    }), 0o644)
    expect(readServiceRecord(deps, OPTIONS.ouroCliHome)).toEqual({
      schemaVersion: 1,
      init: "sysv",
      path: "/etc/init.d/S99ouro",
      socketPath: OPTIONS.socketPath,
    })

    deps.writeFile(serviceRecordPath(OPTIONS.ouroCliHome), JSON.stringify({
      schemaVersion: 1,
      init: "sysv",
      path: "/etc/init.d/S99ouro",
      socketPath: OPTIONS.socketPath,
      supervision: ["not-an-object"],
    }), 0o644)
    expect(readServiceRecord(deps, OPTIONS.ouroCliHome)?.supervision).toBeUndefined()

    expect(parseMaxOldSpaceMb(["--max-old-space-size=160"])).toBe(160)
    expect(parseMaxOldSpaceMb(["--max-old-space-size=0", "--max_old_space_size", "128", "--max-old-space-size", "0"])).toBe(128)
    expect(parseMaxOldSpaceMb(["--max-old-space-size", "abc", "--max-old-space-size=256"])).toBe(256)
    expect(parseMaxOldSpaceMb(["--other"])).toBeNull()
    expect(parseMaxOldSpaceMbFromNodeOptions(" --require foo.js --max-old-space-size=192 ")).toBe(192)
    expect(parseMaxOldSpaceMbFromNodeOptions("   ")).toBeNull()
    expect(parseMaxOldSpaceMbFromNodeOptions(undefined)).toBeNull()

    expect(parseWorkerIdleMinutes(["node", "daemon-entry.js", "--worker-idle-minutes=10"])).toBe(10)
    expect(parseWorkerIdleMinutes(["node", "daemon-entry.js", "--worker-idle-minutes=0", "--worker-idle-minutes", "15", "--worker-idle-minutes", "0"])).toBe(15)
    expect(parseWorkerIdleMinutes(["node", "daemon-entry.js", "--worker-idle-minutes", "abc"])).toBeNull()

    // Direct argv/execArgv override service.json; matching service.json fills omitted limits; different socket is ignored.
    expect(resolveDaemonWorkerLimits({
      argv: ["node", "daemon-entry.js"],
      execArgv: [],
      socketPath: OPTIONS.socketPath,
      serviceRecord: installed.record,
    })).toEqual({ workerMaxOldSpaceMb: 160, workerIdleMs: 600_000 })
    expect(resolveDaemonWorkerLimits({
      argv: ["node", "daemon-entry.js", "--worker-idle-minutes", "5"],
      execArgv: ["--max-old-space-size=128"],
      socketPath: OPTIONS.socketPath,
      serviceRecord: installed.record,
    })).toEqual({ workerMaxOldSpaceMb: 128, workerIdleMs: 300_000 })
    expect(resolveDaemonWorkerLimits({
      argv: ["node", "daemon-entry.js"],
      execArgv: [],
      socketPath: "/tmp/other.sock",
      serviceRecord: installed.record,
    })).toEqual({})
  })

  it("writes a systemd unit that restarts on failure only", () => {
    const unit = generateSystemdUnit(OPTIONS, false)
    expect(unit).toContain(`ExecStart="/opt/node/bin/node" "${OPTIONS.entryPath}" --socket "/tmp/ouroboros-daemon.sock"`)
    expect(unit).toContain(`Environment="HOME=/userdata/ouro"`)
    expect(unit).toContain(`Environment="PATH=/opt/node/bin:/usr/bin:/bin"`)
    expect(unit).toContain("Restart=on-failure")
    expect(unit).toContain("WantedBy=multi-user.target")
    expect(generateSystemdUnit({ ...OPTIONS, envPath: undefined, nodePath: `/odd "dir"\\node` }, true)).toMatchInlineSnapshot(`
      "# Ouro daemon, written by \`ouro service install --init systemd\`.
      [Unit]
      Description=Ouro daemon
      After=network-online.target
      Wants=network-online.target
      StartLimitIntervalSec=600
      StartLimitBurst=5

      [Service]
      Type=simple
      ExecStart="/odd \\"dir\\"\\\\node" "/root/.ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/heart/daemon/daemon-entry.js" --socket "/tmp/ouroboros-daemon.sock"
      Environment="HOME=/userdata/ouro"
      Restart=on-failure
      RestartSec=5
      RestartSteps=7
      RestartMaxDelaySec=600

      [Install]
      WantedBy=default.target
      "
    `)
  })

  it("installs a SysV script, records it, and starts and removes it through the script", () => {
    const deps = fakeDeps(true)
    const result = installLinuxService(deps, OPTIONS, { init: "sysv" })
    expect(result.record).toEqual({ schemaVersion: 1, init: "sysv", path: "/etc/init.d/S99ouro", socketPath: OPTIONS.socketPath })
    expect(deps.files.get("/etc/init.d/S99ouro")).toEqual({ content: generateSysvInitScript(OPTIONS), mode: 0o755 })
    expect(readServiceRecord(deps, OPTIONS.ouroCliHome)).toEqual(result.record)
    expect(deps.runs).toEqual([])
    expect(nerves.emit).toHaveBeenCalledWith(expect.objectContaining({ event: "daemon.service_installed" }))

    expect(startLinuxService(deps, OPTIONS.ouroCliHome, OPTIONS.socketPath)).toBe(true)
    expect(deps.runs).toEqual([["/etc/init.d/S99ouro", ["restart"]]])

    expect(uninstallLinuxService(deps, OPTIONS.ouroCliHome)).toEqual(result.record)
    expect(deps.runs.at(-1)).toEqual(["/etc/init.d/S99ouro", ["stop"]])
    expect(deps.existsFile("/etc/init.d/S99ouro")).toBe(false)
    expect(deps.existsFile(serviceRecordPath(OPTIONS.ouroCliHome))).toBe(false)
    expect(startLinuxService(deps, OPTIONS.ouroCliHome, OPTIONS.socketPath)).toBe(false)
    expect(uninstallLinuxService(deps, OPTIONS.ouroCliHome)).toBeNull()
  })

  it("installs a systemd user unit for a non-root user and drives it with systemctl --user", () => {
    const deps = fakeDeps(false)
    const result = installLinuxService(deps, OPTIONS, { init: "systemd" })
    expect(result.record).toEqual({ schemaVersion: 1, init: "systemd", path: "/userdata/ouro/.config/systemd/user/ouro.service", user: true, socketPath: OPTIONS.socketPath })
    expect(deps.files.get(result.record.path)?.mode).toBe(0o644)
    expect(deps.runs).toEqual([
      ["systemctl", ["--user", "daemon-reload"]],
      ["systemctl", ["--user", "enable", "ouro.service"]],
    ])
    expect(startLinuxService(deps, OPTIONS.ouroCliHome, OPTIONS.socketPath)).toBe(true)
    expect(deps.runs.at(-1)).toEqual(["systemctl", ["--user", "start", "ouro.service"]])
    uninstallLinuxService(deps, OPTIONS.ouroCliHome)
    expect(deps.runs.slice(-2)).toEqual([
      ["systemctl", ["--user", "disable", "--now", "ouro.service"]],
      ["systemctl", ["--user", "daemon-reload"]],
    ])
  })

  it("installs a system unit as root at a chosen path", () => {
    const deps = fakeDeps(true)
    const result = installLinuxService(deps, OPTIONS, { init: "systemd", path: "/lib/systemd/system/ouro-agent.service", socketPath: OPTIONS.socketPath })
    expect(result.record).toEqual({ schemaVersion: 1, init: "systemd", path: "/lib/systemd/system/ouro-agent.service", socketPath: OPTIONS.socketPath })
    expect(deps.runs).toEqual([
      ["systemctl", ["daemon-reload"]],
      ["systemctl", ["enable", "ouro-agent.service"]],
    ])
  })

  it("uninstalls even when the service is already stopped, disabled or deleted", () => {
    const sysv = fakeDeps(true)
    installLinuxService(sysv, OPTIONS, { init: "sysv" })
    sysv.run = () => { throw new Error("not running") }
    expect(uninstallLinuxService(sysv, OPTIONS.ouroCliHome)?.init).toBe("sysv")

    const gone = fakeDeps(true)
    installLinuxService(gone, OPTIONS, { init: "sysv" })
    gone.removeFile("/etc/init.d/S99ouro")
    expect(uninstallLinuxService(gone, OPTIONS.ouroCliHome)?.init).toBe("sysv")
    expect(gone.runs).toEqual([])

    const unit = fakeDeps(true)
    installLinuxService(unit, OPTIONS, { init: "systemd" })
    const runs: string[][] = []
    unit.run = (_file, args) => {
      runs.push(args)
      if (args[0] === "disable") throw new Error("not enabled")
    }
    expect(uninstallLinuxService(unit, OPTIONS.ouroCliHome)?.init).toBe("systemd")
    expect(runs.at(-1)).toEqual(["daemon-reload"])
  })

  it("leaves the start to the caller for another socket or a refused start", () => {
    const deps = fakeDeps(true)
    installLinuxService(deps, OPTIONS, { init: "sysv" })
    expect(startLinuxService(deps, OPTIONS.ouroCliHome, "/tmp/other.sock")).toBe(false)
    expect(deps.runs).toEqual([])
    deps.run = () => { throw new Error("init.d refused") }
    expect(startLinuxService(deps, OPTIONS.ouroCliHome, OPTIONS.socketPath)).toBe(false)
    expect(nerves.emit).toHaveBeenCalledWith(expect.objectContaining({ event: "daemon.service_start_failed", meta: expect.objectContaining({ error: "init.d refused" }) }))
    deps.run = () => { throw "exit 1" }
    expect(startLinuxService(deps, OPTIONS.ouroCliHome, OPTIONS.socketPath)).toBe(false)
    expect(nerves.emit).toHaveBeenCalledWith(expect.objectContaining({ meta: expect.objectContaining({ error: "exit 1" }) }))
  })

  it("ignores a missing, unreadable or foreign service record", () => {
    const deps = fakeDeps(true)
    const recordPath = serviceRecordPath(OPTIONS.ouroCliHome)
    expect(readServiceRecord(deps, OPTIONS.ouroCliHome)).toBeNull()
    for (const content of ["not json", JSON.stringify({ schemaVersion: 2, init: "sysv", path: "/x" }), JSON.stringify({ schemaVersion: 1, init: "runit", path: "/x" }), JSON.stringify({ schemaVersion: 1, init: "sysv" }), JSON.stringify({ schemaVersion: 1, init: "sysv", path: "/x" })]) {
      deps.writeFile(recordPath, content, 0o644)
      expect(readServiceRecord(deps, OPTIONS.ouroCliHome)).toBeNull()
    }
  })
})

describe("the generated SysV script, run for real", () => {
  // ouro up replaces an older daemon by stopping it (the daemon exits 0, so its supervisor
  // winds down) and then starting the service. `start` in that moment sees the old
  // supervisor, says "already running", and nothing brings a daemon back; `restart`
  // must always end with a fresh daemon.
  it("brings a daemon back when restarted the moment the old one exits cleanly", async () => {
    const fs = await import("node:fs")
    const os = await import("node:os")
    const path = await import("node:path")
    const { spawnSync } = await import("node:child_process")
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "sysv-real-"))
    const cliHome = path.join(root, ".ouro-cli")
    fs.mkdirSync(cliHome, { recursive: true })
    const pids = path.join(root, "daemon-pids")
    const entry = path.join(root, "fake-daemon.cjs")
    // A daemon that records its pid and exits 0 on SIGTERM. Asked to stop (as daemon.stop
    // does), it closes its socket at once (here: writes a "stopped" marker) and takes a
    // second to wind down, as a real daemon does; that second is when `up` starts the service.
    fs.writeFileSync(entry, [
      'const fs = require("fs")',
      `fs.appendFileSync(${JSON.stringify(pids)}, process.pid + "\\n")`,
      `const stopFile = ${JSON.stringify(path.join(root, "stop-"))} + process.pid`,
      "process.on('SIGTERM', () => process.exit(0))",
      "const poll = setInterval(() => { if (fs.existsSync(stopFile)) { clearInterval(poll); fs.writeFileSync(stopFile + '.closed', ''); setTimeout(() => process.exit(0), 1000) } }, 20)",
    ].join("\n"))
    const script = path.join(root, "S99ouro")
    fs.writeFileSync(script, generateSysvInitScript({ ...OPTIONS, nodePath: process.execPath, entryPath: entry, homeDir: root, ouroCliHome: cliHome, socketPath: path.join(root, "d.sock"), envPath: process.env.PATH }), { mode: 0o755 })
    const readPids = () => (fs.existsSync(pids) ? fs.readFileSync(pids, "utf8").trim().split("\n").filter(Boolean) : [])
    const waitFor = async (check: () => boolean, ms = 10_000) => {
      const deadline = Date.now() + ms
      while (Date.now() < deadline) { if (check()) return true; await new Promise((r) => setTimeout(r, 50)) }
      return false
    }
    try {
      expect(spawnSync(script, ["start"], { encoding: "utf8" }).stdout).toContain("ouro: started")
      expect(await waitFor(() => readPids().length === 1)).toBe(true)
      const first = readPids()[0]!
      fs.writeFileSync(path.join(root, `stop-${first}`), "")
      expect(await waitFor(() => fs.existsSync(path.join(root, `stop-${first}.closed`)))).toBe(true)
      expect(spawnSync(script, ["restart"], { encoding: "utf8" }).status).toBe(0)
      expect(await waitFor(() => readPids().length === 2)).toBe(true)
      const second = readPids()[1]!
      expect(second).not.toBe(first)
      expect(() => process.kill(Number(second), 0)).not.toThrow()
      expect(spawnSync(script, ["status"], { encoding: "utf8" }).stdout).toContain("ouro: running")
    } finally {
      spawnSync(script, ["stop"], { encoding: "utf8" })
    }
  }, 30_000)
})
