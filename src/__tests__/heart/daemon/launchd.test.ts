import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import {
  bootoutLaunchAgentByLabel,
  generateDaemonPlist,
  foreignDaemonProgram,
  ForeignDaemonJobError,
  uninstallLaunchAgent,
  isDaemonInstalled,
  keepsV1Running,
  DAEMON_PLIST_LABEL,
  writeLaunchAgentPlist,
} from "../../../heart/daemon/launchd"
import type { LaunchdDeps, DaemonPlistOptions } from "../../../heart/daemon/launchd"

describe("launchd daemon management", () => {
  let tmpHome: string
  let launchAgentsDir: string

  beforeEach(() => {
    tmpHome = fs.mkdtempSync(path.join(os.tmpdir(), "launchd-test-"))
    launchAgentsDir = path.join(tmpHome, "Library", "LaunchAgents")
    fs.mkdirSync(launchAgentsDir, { recursive: true })
  })

  afterEach(() => {
    fs.rmSync(tmpHome, { recursive: true, force: true })
    vi.restoreAllMocks()
  })

  function makeDeps(overrides?: Partial<LaunchdDeps>): LaunchdDeps {
    return {
      exec: vi.fn(),
      writeFile: (p: string, c: string) => fs.writeFileSync(p, c, "utf-8"),
      removeFile: (p: string) => fs.rmSync(p, { force: true }),
      existsFile: (p: string) => fs.existsSync(p),
      mkdirp: (dir: string) => fs.mkdirSync(dir, { recursive: true }),
      homeDir: tmpHome,
      userUid: 501,
      job: { loaded: () => null, plist: () => null },
      ...overrides,
    }
  }

  const defaultPlistOptions: DaemonPlistOptions = {
    entryPath: "/usr/local/lib/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-bot-entry.js",
    socketPath: "/tmp/ouro-daemon.sock",
    nodePath: "/usr/local/bin/node",
  }

  describe("DAEMON_PLIST_LABEL", () => {
    it("is bot.ouro.daemon", () => {
      expect(DAEMON_PLIST_LABEL).toBe("bot.ouro.daemon")
    })
  })

  describe("generateDaemonPlist", () => {
    it("generates valid plist XML with correct ProgramArguments", () => {
      const xml = generateDaemonPlist(defaultPlistOptions)

      expect(xml).toContain("<!DOCTYPE plist")
      expect(xml).toContain("<plist version=\"1.0\">")
      expect(xml).toContain(`<string>${DAEMON_PLIST_LABEL}</string>`)
      expect(xml).toContain("<string>/usr/local/bin/node</string>")
      expect(xml).toContain("<string>/usr/local/lib/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-bot-entry.js</string>")
      expect(xml).toContain("<string>--socket</string>")
      expect(xml).toContain("<string>/tmp/ouro-daemon.sock</string>")
    })

    it("includes KeepAlive true", () => {
      const xml = generateDaemonPlist(defaultPlistOptions)

      expect(xml).toContain("<key>KeepAlive</key>")
      expect(xml).toMatch(/<key>KeepAlive<\/key>\s*<true\/>/)
    })

    it("includes RunAtLoad true for boot startup", () => {
      const xml = generateDaemonPlist(defaultPlistOptions)

      expect(xml).toContain("<key>RunAtLoad</key>")
      expect(xml).toMatch(/<key>RunAtLoad<\/key>\s*<true\/>/)
    })

    it("includes StandardOutPath but NOT StandardErrorPath when logDir provided", () => {
      // PR 1 decision: we no longer emit StandardErrorPath. The daemon's
      // nerves ndjson pipeline is the source of truth for diagnostics, and
      // writing raw stderr to an unrotated file previously grew to 366 MB.
      const xml = generateDaemonPlist({
        ...defaultPlistOptions,
        logDir: "/tmp/logs",
      })

      expect(xml).toContain("<key>StandardOutPath</key>")
      expect(xml).toContain("/tmp/logs/ouro-daemon-stdout.log")
      expect(xml).not.toContain("<key>StandardErrorPath</key>")
      expect(xml).not.toContain("ouro-daemon-stderr.log")
    })

    it("includes Label key", () => {
      const xml = generateDaemonPlist(defaultPlistOptions)

      expect(xml).toContain("<key>Label</key>")
      expect(xml).toContain(`<string>${DAEMON_PLIST_LABEL}</string>`)
    })

    it("omits log paths when logDir is not provided", () => {
      const xml = generateDaemonPlist({
        entryPath: "/path/entry.js",
        socketPath: "/tmp/sock",
        nodePath: "/usr/bin/node",
      })

      // Should still be valid plist but without StandardOutPath/StandardErrorPath
      expect(xml).toContain("<plist version=\"1.0\">")
    })

    it("includes EnvironmentVariables with PATH when envPath is provided", () => {
      const xml = generateDaemonPlist({
        ...defaultPlistOptions,
        envPath: "/usr/local/bin:/usr/bin:/bin",
      })

      expect(xml).toContain("<key>EnvironmentVariables</key>")
      expect(xml).toContain("<key>PATH</key>")
      expect(xml).toContain("<string>/usr/local/bin:/usr/bin:/bin</string>")
    })

    it("omits EnvironmentVariables section when envPath is undefined", () => {
      const xml = generateDaemonPlist(defaultPlistOptions)

      expect(xml).not.toContain("<key>EnvironmentVariables</key>")
      expect(xml).not.toContain("<key>PATH</key>")
    })

    it("renders envPath value verbatim inside the string element", () => {
      const customPath = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
      const xml = generateDaemonPlist({
        ...defaultPlistOptions,
        envPath: customPath,
      })

      expect(xml).toContain(`<string>${customPath}</string>`)
    })
  })

  describe("writeLaunchAgentPlist", () => {
    it("writes the plist and creates the log directory when requested directly", () => {
      const deps = makeDeps()
      const logDir = path.join(tmpHome, "logs", "daemon")

      const plistPath = writeLaunchAgentPlist(deps, {
        ...defaultPlistOptions,
        logDir,
      })

      expect(plistPath).toBe(path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`))
      expect(fs.existsSync(plistPath)).toBe(true)
      expect(fs.existsSync(logDir)).toBe(true)
    })

    it("creates LaunchAgents directory if it does not exist", () => {
      const newHome = fs.mkdtempSync(path.join(os.tmpdir(), "launchd-newdir-"))
      const deps = makeDeps({ homeDir: newHome })

      writeLaunchAgentPlist(deps, defaultPlistOptions)

      const newLaunchAgentsDir = path.join(newHome, "Library", "LaunchAgents")
      expect(fs.existsSync(newLaunchAgentsDir)).toBe(true)

      fs.rmSync(newHome, { recursive: true, force: true })
    })
  })

  describe("uninstallLaunchAgent", () => {
    it("calls launchctl bootout and removes plist file", () => {
      const deps = makeDeps()
      const plistPath = path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`)
      fs.writeFileSync(plistPath, "test-plist", "utf-8")

      uninstallLaunchAgent(deps)

      expect(deps.exec).toHaveBeenCalledWith(
        expect.stringContaining("launchctl bootout gui/501"),
      )
      expect(fs.existsSync(plistPath)).toBe(false)
    })

    it("handles missing plist file gracefully", () => {
      const deps = makeDeps()

      expect(() => uninstallLaunchAgent(deps)).not.toThrow()
      expect(deps.exec).toHaveBeenCalledWith("launchctl bootout gui/501/bot.ouro.daemon")
    })

    it("handles launchctl bootout failure gracefully", () => {
      const exec = vi.fn().mockImplementation(() => {
        throw new Error("not loaded")
      })
      const deps = makeDeps({ exec })
      const plistPath = path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`)
      fs.writeFileSync(plistPath, "test-plist", "utf-8")

      expect(() => uninstallLaunchAgent(deps)).not.toThrow()
      expect(fs.existsSync(plistPath)).toBe(false)
    })
  })

  describe("bootoutLaunchAgentByLabel", () => {
    it("boots out a loaded launch agent even when no plist path is available", () => {
      const deps = makeDeps()

      bootoutLaunchAgentByLabel(deps)

      expect(deps.exec).toHaveBeenCalledWith("launchctl bootout gui/501/bot.ouro.daemon")
    })

    it("treats a missing loaded launch agent as best-effort", () => {
      const deps = makeDeps({
        exec: vi.fn(() => {
          throw new Error("service not found")
        }),
      })

      expect(() => bootoutLaunchAgentByLabel(deps)).not.toThrow()
    })

    it("stringifies non-Error launchctl bootout failures", () => {
      const deps = makeDeps({
        exec: vi.fn(() => {
          throw "service not found"
        }),
      })

      expect(() => bootoutLaunchAgentByLabel(deps)).not.toThrow()
    })
  })

  describe("another program under the daemon label (ourostack/ouroboros#2557)", () => {
    const v1Plist = generateDaemonPlist({
      nodePath: "/opt/homebrew/bin/node",
      entryPath: "/Users/someone/.ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/heart/daemon/daemon-entry.js",
      socketPath: "/tmp/ouroboros-daemon.sock",
    })
    const v2Plist = v1Plist.replace(
      /<key>ProgramArguments<\/key>[\s\S]*?<\/array>/,
      "<key>ProgramArguments</key>\n  <array>\n    <string>/Users/someone/.local/bin/ouro-v2</string>\n    <string>up</string>\n    <string>--foreground</string>\n  </array>",
    )
    const v2Loaded = [
      "gui/501/bot.ouro.daemon = {",
      "\tactive count = 1",
      "\tpath = /Users/someone/Library/LaunchAgents/bot.ouro.daemon.plist",
      "\tprogram = /Users/someone/.local/bin/ouro-v2",
      "\targuments = {",
      "\t\t/Users/someone/.local/bin/ouro-v2",
      "\t\tup",
      "\t\t--foreground",
      "\t}",
      "}",
    ].join("\n")
    const v1Loaded = v2Loaded
      .replace("\t\t/Users/someone/.local/bin/ouro-v2\n\t\tup\n\t\t--foreground", "\t\t/opt/homebrew/bin/node\n\t\t/x/dist/heart/daemon/daemon-entry.js")

    function job(loaded: string | null, plist: string | null) {
      return { loaded: () => loaded, plist: () => plist }
    }

    it("names ouro-v2 when launchd runs it, even after the plist on disk was rewritten for v1", () => {
      expect(foreignDaemonProgram(job(v2Loaded, v1Plist))).toBe("/Users/someone/.local/bin/ouro-v2")
    })

    it("names ouro-v2 from the plist on disk when the job is not loaded", () => {
      expect(foreignDaemonProgram(job(null, v2Plist))).toBe("/Users/someone/.local/bin/ouro-v2")
    })

    it("names ouro-v2 from the plist on disk when launchd runs v1", () => {
      expect(foreignDaemonProgram(job(v1Loaded, v2Plist))).toBe("/Users/someone/.local/bin/ouro-v2")
    })

    it("treats a free label, v1's own job, and an unreadable file as ours", () => {
      expect(foreignDaemonProgram(job(null, null))).toBeNull()
      expect(foreignDaemonProgram(job(v1Loaded, v1Plist))).toBeNull()
      expect(foreignDaemonProgram(job("no job here", "old-plist"))).toBeNull()
      expect(foreignDaemonProgram(job(null, "<key>ProgramArguments</key><array></array>"))).toBeNull()
    })

    it("takes the loaded job for v1's only on the socket asked about", () => {
      const withSocket = v1Loaded.replace("daemon-entry.js", "daemon-entry.js\n\t\t--socket\n\t\t/tmp/ouroboros-daemon.sock")
      expect(keepsV1Running(job(withSocket, v1Plist), "/tmp/ouroboros-daemon.sock")).toBe(true)
      expect(keepsV1Running(job(withSocket, v1Plist), "/tmp/a-test.sock")).toBe(false)
      expect(keepsV1Running(job(null, v1Plist), "/tmp/ouroboros-daemon.sock")).toBe(false)
      expect(keepsV1Running(job("no job here", v1Plist), "/tmp/ouroboros-daemon.sock")).toBe(false)
      expect(keepsV1Running(job(withSocket, v2Plist), "/tmp/ouroboros-daemon.sock")).toBe(false)
    })

    it("refuses to write the plist over ouro-v2's job and says how to run both", () => {
      const plistPath = path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`)
      fs.writeFileSync(plistPath, v2Plist, "utf-8")
      const deps = makeDeps({ job: job(null, v2Plist) })

      expect(() => writeLaunchAgentPlist(deps, defaultPlistOptions)).toThrow(ForeignDaemonJobError)
      expect(() => writeLaunchAgentPlist(deps, defaultPlistOptions)).toThrow(
        "bot.ouro.daemon runs /Users/someone/.local/bin/ouro-v2, not the ouro daemon, so ouro leaves it alone. To run both, move that job to its own label (ouro-v2 uses bot.ouro.v2.<agent>); `ouro-v2 doctor` shows how.",
      )
      expect(fs.readFileSync(plistPath, "utf-8")).toBe(v2Plist)
    })

    it("refuses to write when launchd runs ouro-v2 though the file on disk is v1's", () => {
      const deps = makeDeps({ job: job(v2Loaded, v1Plist) })

      expect(() => writeLaunchAgentPlist(deps, defaultPlistOptions)).toThrow(ForeignDaemonJobError)
      expect(fs.existsSync(path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`))).toBe(false)
    })

    it("does not boot out ouro-v2's job", () => {
      const deps = makeDeps({ job: job(v2Loaded, v2Plist) })

      bootoutLaunchAgentByLabel(deps)

      expect(deps.exec).not.toHaveBeenCalled()
    })

    it("does not uninstall ouro-v2's job, and says it did nothing", () => {
      const plistPath = path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`)
      fs.writeFileSync(plistPath, v2Plist, "utf-8")
      const deps = makeDeps({ job: job(v2Loaded, v2Plist) })

      expect(uninstallLaunchAgent(deps)).toBe(false)

      expect(deps.exec).not.toHaveBeenCalled()
      expect(fs.readFileSync(plistPath, "utf-8")).toBe(v2Plist)
    })

    it("still rewrites, boots out and uninstalls its own v1 job", () => {
      const deps = makeDeps({ job: job(v1Loaded, v1Plist) })

      expect(writeLaunchAgentPlist(deps, defaultPlistOptions)).toBe(path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`))
      bootoutLaunchAgentByLabel(deps)
      expect(deps.exec).toHaveBeenCalledWith("launchctl bootout gui/501/bot.ouro.daemon")
      expect(uninstallLaunchAgent(deps)).toBe(true)
    })
  })

  describe("isDaemonInstalled", () => {
    it("returns true when plist file exists", () => {
      const deps = makeDeps()
      const plistPath = path.join(launchAgentsDir, `${DAEMON_PLIST_LABEL}.plist`)
      fs.writeFileSync(plistPath, "plist-content", "utf-8")

      expect(isDaemonInstalled(deps)).toBe(true)
    })

    it("returns false when plist file does not exist", () => {
      const deps = makeDeps()

      expect(isDaemonInstalled(deps)).toBe(false)
    })
  })
})
