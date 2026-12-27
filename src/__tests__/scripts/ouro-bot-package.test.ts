import { describe, expect, it } from "vitest"
import { spawnSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { OURO_RECOVERY_LAUNCHER_SCRIPT } from "../../heart/versioning/ouro-recovery-launcher"

const wrapperPath = path.resolve(__dirname, "../../../packages/ouro.bot/index.js")
const wrapperPackagePath = path.resolve(__dirname, "../../../packages/ouro.bot/package.json")
const wrapperPackageVersion = JSON.parse(fs.readFileSync(wrapperPackagePath, "utf8")).version as string
const entryRelPath = path.join("node_modules", "@ouro.bot", "cli", "dist", "heart", "daemon", "ouro-entry.js")

function installedEntryScript(version: string): string {
  return [
    "#!/usr/bin/env node",
    `const version = ${JSON.stringify(version)}`,
    "if (process.argv.slice(2).includes(\"--version\")) {",
    "  process.stdout.write(version + \"\\n\")",
    "} else {",
    "  process.stdout.write(\"ran installed ouro \" + JSON.stringify(process.argv.slice(2)) + \"\\n\")",
    "}",
    "",
  ].join("\n")
}

function writeInstalledRuntime(home: string, version: string): void {
  const versionDir = path.join(home, ".ouro-cli", "versions", version)
  const entry = path.join(versionDir, entryRelPath)
  fs.mkdirSync(path.dirname(entry), { recursive: true })
  fs.writeFileSync(entry, installedEntryScript(version), { mode: 0o755 })

  const currentLink = path.join(home, ".ouro-cli", "CurrentVersion")
  fs.rmSync(currentLink, { force: true })
  fs.symlinkSync(versionDir, currentLink)
}

/** `failure` is what npm prints for the exact version; `older` is what it then serves for the versions before it. */
interface FakeNpm { failure?: string; older?: string }

function writeFakeNpm(binDir: string, version: string, { failure, older }: FakeNpm): void {
  const fakeNpmPath = path.join(binDir, "npm")
  const installedEntry = installedEntryScript(older ?? version)
  const script = `#!/usr/bin/env node
const fs = require("fs")
const path = require("path")

const args = process.argv.slice(2)
if (args[0] === "view") {
  process.stderr.write("wrapper must not query npm view during bootstrap: " + JSON.stringify(args) + "\\n")
  process.exit(1)
}

if (args[0] === "install") {
  if (!args.includes("--ignore-scripts")) {
    process.stderr.write("npm error gyp ERR! not found: make\\n")
    process.exit(1)
  }
  const prefixIndex = args.indexOf("--prefix")
  const prefix = args[prefixIndex + 1]
  const packageRef = args.find((arg) => arg.startsWith("@ouro.bot/cli@"))
  const failure = ${JSON.stringify(failure ?? "")}
  if (failure && packageRef === ${JSON.stringify(`@ouro.bot/cli@${version}`)}) {
    process.stderr.write(failure)
    process.exit(1)
  }
  if (packageRef !== ${JSON.stringify(`@ouro.bot/cli@${older ? "<" : ""}${version}`)}) {
    process.stderr.write("unexpected cli package ref: " + JSON.stringify(packageRef) + "\\n")
    process.exit(1)
  }
  const entry = path.join(prefix, "node_modules", "@ouro.bot", "cli", "dist", "heart", "daemon", "ouro-entry.js")
  fs.mkdirSync(path.dirname(entry), { recursive: true })
  fs.writeFileSync(entry, ${JSON.stringify(installedEntry)})
  fs.chmodSync(entry, 0o755)
  fs.writeFileSync(path.join(prefix, "node_modules", "@ouro.bot", "cli", "package.json"), ${JSON.stringify(JSON.stringify({ version: older ?? version }))})
  process.exit(0)
}

process.stderr.write("unexpected fake npm args: " + JSON.stringify(args) + "\\n")
process.exit(1)
`
  fs.writeFileSync(fakeNpmPath, script, { mode: 0o755 })
}

function runWrapper(args: string[], options: { version?: string; shell?: string; setupHome?: (home: string) => void; npm?: FakeNpm } = {}) {
  const { version = wrapperPackageVersion, shell = "/bin/zsh", setupHome, npm = {} } = options
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-bot-package-test-"))
  const home = path.join(root, "home")
  const binDir = path.join(root, "bin")
  fs.mkdirSync(home, { recursive: true })
  fs.mkdirSync(binDir, { recursive: true })
  writeFakeNpm(binDir, version, npm)
  setupHome?.(home)

  const result = spawnSync(process.execPath, [wrapperPath, ...args], {
    env: {
      ...process.env,
      HOME: home,
      PATH: `${binDir}${path.delimiter}${process.env.PATH || ""}`,
      SHELL: shell,
    },
    encoding: "utf-8",
  })

  return {
    ...result,
    home,
    cleanup: () => fs.rmSync(root, { recursive: true, force: true }),
  }
}

describe("ouro.bot package bootstrap", () => {
  it("passes CLI args through after a fresh first install", () => {
    const result = runWrapper(["--version"])
    try {
      expect(result.status, result.stderr).toBe(0)
      expect(result.stdout).toBe(`${wrapperPackageVersion}\n`)
      expect(result.stderr).toContain("ouro is ready")
    } finally {
      result.cleanup()
    }
  })

  it("activates its exact bundled version and replaces a newer current version, leaving updates on", () => {
    const installedVersion = "999.0.0"
    const result = runWrapper(["--version"], {
      setupHome: (home) => writeInstalledRuntime(home, installedVersion),
    })
    try {
      expect(result.status, result.stderr).toBe(0)
      expect(result.stdout).toBe(`${wrapperPackageVersion}\n`)
      expect(result.stderr).toContain(`ouro updated to ${wrapperPackageVersion}`)
      expect(fs.readlinkSync(path.join(result.home, ".ouro-cli", "CurrentVersion"))).toContain(wrapperPackageVersion)
      expect(JSON.parse(fs.readFileSync(path.join(result.home, ".ouro-cli", "version-intent.json"), "utf8"))).toEqual({
        schemaVersion: 1,
        mode: "latest",
        targetVersion: wrapperPackageVersion,
      })
      expect(fs.existsSync(path.join(result.home, ".ouro-cli", "bin", "ouro-launcher.js"))).toBe(true)
    } finally {
      result.cleanup()
    }
  })

  it.each([
    ["0.0.1", "older", "latest"],
    [wrapperPackageVersion, "equal", "latest"],
    ["0.0.1", "older", "pinned"],
    [wrapperPackageVersion, "equal", "pinned"],
  ])("leaves updates on after installing over %s (%s, was %s)", (installedVersion, _age, mode) => {
    const result = runWrapper(["--version"], {
      setupHome: (home) => {
        writeInstalledRuntime(home, installedVersion)
        fs.writeFileSync(path.join(home, ".ouro-cli", "version-intent.json"), JSON.stringify({
          schemaVersion: 1,
          mode,
          targetVersion: installedVersion,
        }))
      },
    })
    try {
      expect(result.status, result.stderr).toBe(0)
      expect(result.stdout).toBe(`${wrapperPackageVersion}\n`)
      expect(JSON.parse(fs.readFileSync(path.join(result.home, ".ouro-cli", "version-intent.json"), "utf8"))).toEqual({
        schemaVersion: 1,
        mode: "latest",
        targetVersion: wrapperPackageVersion,
      })
    } finally {
      result.cleanup()
    }
  })

  it("installs the recovery launcher before creating version intent", () => {
    const result = runWrapper(["--version"], {
      setupHome: (home) => {
        fs.mkdirSync(path.join(home, ".ouro-cli"), { recursive: true })
        fs.writeFileSync(path.join(home, ".ouro-cli", "bin"), "blocks launcher directory")
      },
    })
    try {
      expect(result.status).not.toBe(0)
      expect(fs.existsSync(path.join(result.home, ".ouro-cli", "version-intent.json"))).toBe(false)
    } finally {
      result.cleanup()
    }
  })

  it("recovery launcher reconciles CurrentVersion to committed intent before execution", () => {
    const otherVersion = "999.0.0"
    const result = runWrapper(["--version"], {
      setupHome: (home) => writeInstalledRuntime(home, otherVersion),
    })
    try {
      expect(result.status, result.stderr).toBe(0)
      const currentLink = path.join(result.home, ".ouro-cli", "CurrentVersion")
      fs.unlinkSync(currentLink)
      fs.symlinkSync(path.join(result.home, ".ouro-cli", "versions", otherVersion), currentLink)

      const launcher = path.join(result.home, ".ouro-cli", "bin", "ouro-launcher.js")
      expect(fs.readFileSync(launcher, "utf8")).toBe(OURO_RECOVERY_LAUNCHER_SCRIPT)
      const intent = path.join(result.home, ".ouro-cli", "version-intent.json")
      const before = [fs.lstatSync(currentLink).ino, fs.statSync(intent).mtimeMs]
      for (const args of [["status"], ["status", "--json"], ["--agent", "tester", "status"], ["update", "--check"]]) {
        const read = spawnSync(process.execPath, [launcher, ...args], { env: { HOME: result.home }, encoding: "utf8" })
        expect(read.status, read.stderr).toBe(0)
        expect(fs.readlinkSync(currentLink)).toContain(otherVersion)
        expect([fs.lstatSync(currentLink).ino, fs.statSync(intent).mtimeMs]).toEqual(before)
      }
      const recovery = spawnSync(process.execPath, [launcher, "--version"], {
        env: { ...process.env, HOME: result.home },
        encoding: "utf8",
      })

      expect(recovery.status, recovery.stderr).toBe(0)
      expect(recovery.stdout).toBe(`${wrapperPackageVersion}\n`)
      expect(fs.readlinkSync(currentLink)).toContain(wrapperPackageVersion)
      expect(fs.statSync(path.join(result.home, ".ouro-cli", "bin", "ouro-launcher.js")).mode & 0o777).toBe(0o755)
    } finally {
      result.cleanup()
    }
  })

  it("always passes through to CLI on first install (hatch-or-clone flow)", () => {
    const result = runWrapper([])
    try {
      // First install with no args now passes through to CLI
      // (previously stopped early with "Then run: ouro")
      expect(result.stderr).toContain("ouro is ready")
      // CLI is invoked — may produce output from the hatch/clone flow
      // We just verify the wrapper ran without a hard crash
      expect(result.status === 0 || result.status === 1).toBe(true)
    } finally {
      result.cleanup()
    }
  })

  it("shows shell-aware PATH hint on first install (zsh)", () => {
    const result = runWrapper(["--version"], { shell: "/bin/zsh" })
    try {
      expect(result.stderr).toContain("source ~/.zshrc")
    } finally {
      result.cleanup()
    }
  })

  it("shows shell-aware PATH hint on first install (bash)", () => {
    const result = runWrapper(["--version"], { shell: "/bin/bash" })
    try {
      // macOS uses .bash_profile, Linux uses .bashrc
      const expectedProfile = process.platform === "darwin" ? "~/.bash_profile" : "~/.bashrc"
      expect(result.stderr).toContain(`source ${expectedProfile}`)
    } finally {
      result.cleanup()
    }
  })

  it("shows shell-aware PATH hint on first install (fish)", () => {
    const result = runWrapper(["--version"], { shell: "/usr/bin/fish" })
    try {
      expect(result.stderr).toContain("source ~/.config/fish/config.fish")
    } finally {
      result.cleanup()
    }
  })

  it("shows generic PATH hint on first install (unknown shell)", () => {
    const result = runWrapper(["--version"], { shell: "/bin/tcsh" })
    try {
      expect(result.stderr).toContain("restart your shell")
    } finally {
      result.cleanup()
    }
  })

  const notListed = `npm error code ETARGET\nnpm error notarget No matching version found for @ouro.bot/cli@${wrapperPackageVersion}.\n`
  const tarballMissing = `npm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/@ouro.bot/cli/-/cli-${wrapperPackageVersion}.tgz\n`
  const older = "0.1.0-alpha.7"

  it.each([
    ["the version isn't listed, on a first install", notListed, null],
    ["its tarball is a 404, on a first install", tarballMissing, null],
    ["the version isn't listed, on an update", notListed, "0.0.1"],
    ["an earlier install left half a folder", notListed, "partial"],
    ["the version it falls back to is already installed", notListed, older],
  ])("installs the newest version before its own when %s", (_name, failure, installed) => {
    const result = runWrapper(["--version"], {
      npm: { failure, older },
      setupHome: (home) => { 
        if (installed === "partial") fs.mkdirSync(path.join(home, ".ouro-cli", "versions", older, "node_modules"), { recursive: true })
        else if (installed) writeInstalledRuntime(home, installed)
      },
    })
    try {
      const ouroHome = path.join(result.home, ".ouro-cli")
      expect(result.status, result.stderr).toBe(0)
      expect(result.stdout).toBe(`${older}\n`)
      expect(result.stderr).toContain(`npm isn't serving ${wrapperPackageVersion} yet`)
      expect(path.basename(fs.readlinkSync(path.join(ouroHome, "CurrentVersion")))).toBe(older)
      expect(JSON.parse(fs.readFileSync(path.join(ouroHome, "version-intent.json"), "utf8")).targetVersion).toBe(older)
      expect(fs.readdirSync(path.join(ouroHome, "versions"))).not.toContain(wrapperPackageVersion)
      expect(fs.readdirSync(path.join(ouroHome, "staging"))).toEqual([])
    } finally {
      result.cleanup()
    }
  })

  it.each([
    ["npm error code ENOTFOUND\nnpm error syscall getaddrinfo\nnpm error network request to https://registry.npmjs.org failed\n", "network request to https://registry.npmjs.org failed"],
    ["npm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/@ouro.bot%2fcli - Not found\n", "404 Not Found - GET https://registry.npmjs.org/@ouro.bot%2fcli - Not found"],
    ["sh: npm: command not found\n", "sh: npm: command not found"],
    ["npm warn deprecated something\n", "Command failed: npm install"],
  ])("stops with one plain line and keeps the installed version when npm fails: %j", (failure, reason) => {
    const result = runWrapper(["--version"], {
      npm: { failure },
      setupHome: (home) => writeInstalledRuntime(home, "0.0.1"),
    })
    try {
      const ouroHome = path.join(result.home, ".ouro-cli")
      expect(result.status).toBe(1)
      const lines = result.stderr.trimEnd().split("\n")
      expect(lines).toHaveLength(2)
      expect(lines[1]).toContain(`could not install ouro ${wrapperPackageVersion}: ${reason}`)
      expect(lines[1]).toMatch(/\. ouro 0\.0\.1 is still installed\. To try again, run: npx ouro\.bot@latest$/)
      expect(fs.readdirSync(path.join(ouroHome, "versions"))).toEqual(["0.0.1"])
      const kept = spawnSync(process.execPath, [path.join(ouroHome, "bin", "ouro-launcher.js"), "--version"], { env: { ...process.env, HOME: result.home }, encoding: "utf8" })
      expect(kept.stdout).toBe("0.0.1\n")
    } finally {
      result.cleanup()
    }
  })

  it("keeps an installed version newer than the one npm falls back to", () => {
    const newer = "0.1.0-alpha.10"
    const result = runWrapper(["--version"], {
      npm: { failure: notListed, older },
      setupHome: (home) => writeInstalledRuntime(home, newer),
    })
    try {
      expect(result.status, result.stderr).toBe(0)
      expect(result.stdout).toBe(`${newer}\n`)
      expect(result.stderr).toContain(`keeping ouro ${newer}, which is newer than ${older}`)
      expect(JSON.parse(fs.readFileSync(path.join(result.home, ".ouro-cli", "version-intent.json"), "utf8")).targetVersion).toBe(newer)
    } finally {
      result.cleanup()
    }
  })

  it("doesn't claim a version is still installed when its folder is gone", () => {
    const result = runWrapper(["--version"], {
      npm: { failure: "npm error code ENOSPC\n" },
      setupHome: (home) => {
        writeInstalledRuntime(home, "0.0.1")
        fs.rmSync(path.join(home, ".ouro-cli", "versions", "0.0.1"), { recursive: true })
      },
    })
    try {
      expect(result.status).toBe(1)
      expect(result.stderr).not.toContain("still installed")
    } finally {
      result.cleanup()
    }
  })
})
