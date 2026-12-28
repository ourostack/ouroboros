import { describe, it, expect, vi, afterEach, beforeEach } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { installOuroCommand, diagnoseOuroPath, refreshInstalledLauncher, type OuroPathInstallerDeps } from "../../../heart/versioning/ouro-path-installer"
import { OURO_RECOVERY_LAUNCHER_SCRIPT, OURO_WRAPPER_SCRIPT } from "../../../heart/versioning/ouro-recovery-launcher"
import { emitNervesEvent } from "../../../nerves/runtime"

vi.mock("../../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn(),
}))

describe("installOuroCommand", () => {
  let written: Record<string, string>
  let appended: Record<string, string>
  let chmoded: Record<string, number>
  let mkdirCalls: string[]
  let unlinked: string[]

  function makeDeps(overrides: Partial<OuroPathInstallerDeps> = {}): OuroPathInstallerDeps {
    written = {}
    appended = {}
    chmoded = {}
    mkdirCalls = []
    unlinked = []
    return {
      homeDir: "/home/test",
      platform: "darwin",
      existsSync: () => false,
      mkdirSync: (p) => { mkdirCalls.push(p) },
      writeFileSync: (p, data) => { written[p] = typeof data === "string" ? data : "" },
      readFileSync: () => { throw new Error("ENOENT") },
      appendFileSync: (p, data) => { appended[p] = (appended[p] ?? "") + data },
      chmodSync: (p, mode) => { chmoded[p] = typeof mode === "number" ? mode : 0 },
      realpathSync: (p) => p,
      lstatSync: () => ({ isSymbolicLink: () => false }) as never,
      unlinkSync: (p) => { unlinked.push(p) },
      renameSync: (oldPath, newPath) => {
        if (oldPath in written) {
          written[newPath] = written[oldPath]
          delete written[oldPath]
        }
      },
      envPath: "/usr/bin:/usr/local/bin",
      shell: "/bin/zsh",
      ...overrides,
    }
  }

  const CORRECT_CONTENT = OURO_WRAPPER_SCRIPT

  beforeEach(() => {
    vi.clearAllMocks()
  })

  it("installs ouro wrapper script to ~/.ouro-cli/bin/ouro", () => {
    const deps = makeDeps()
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.scriptPath).toBe("/home/test/.ouro-cli/bin/ouro")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("#!/bin/sh")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain('exec "$OURO_NODE" "$HOME/.ouro-cli/bin/ouro-launcher.js" "$@"')
    expect(written["/home/test/.ouro-cli/bin/ouro-launcher.js"]).toContain("version-intent.json")
    expect(chmoded["/home/test/.ouro-cli/bin/ouro"]).toBe(0o755)
    expect(mkdirCalls).toContain("/home/test/.ouro-cli/bin")
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.ouro_recovery_launcher_assets_resolved",
    }))
  })

  it("makes script executable with chmod 755", () => {
    const deps = makeDeps()
    installOuroCommand(deps)
    expect(chmoded["/home/test/.ouro-cli/bin/ouro"]).toBe(0o755)
  })

  it("skips if ouro script already exists with correct content", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/home/test/.ouro-cli/bin/ouro-launcher.js",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/home/test/.ouro-cli/bin/ouro-launcher.js") return OURO_RECOVERY_LAUNCHER_SCRIPT
        throw new Error("ENOENT")
      },
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.skippedReason).toBe("already-installed")
    expect(Object.keys(written)).toHaveLength(0)
  })

  it("repairs ouro script when content is stale", () => {
    const staleContent = '#!/bin/sh\nexec npx --yes ouro.bot "$@"\n'
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return staleContent
        throw new Error("ENOENT")
      },
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.scriptPath).toBe("/home/test/.ouro-cli/bin/ouro")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("ouro-launcher.js")
    expect(result.skippedReason).toBeUndefined()
  })

  it("repairs ouro script when content read fails (treats as stale)", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro",
      readFileSync: () => { throw new Error("EACCES") },
    })
    const result = installOuroCommand(deps)

    // When we can't read existing content, we should overwrite it
    expect(result.installed).toBe(true)
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("ouro-launcher.js")
  })

  it("repairs the launcher when its content cannot be read", () => {
    const wrapperPath = "/home/test/.ouro-cli/bin/ouro"
    const launcherPath = "/home/test/.ouro-cli/bin/ouro-launcher.js"
    let launcherReads = 0
    const deps = makeDeps({
      existsSync: (p) => p === wrapperPath || p === launcherPath,
      readFileSync: (p) => {
        if (p === wrapperPath) return CORRECT_CONTENT
        if (p === launcherPath && launcherReads++ === 0) throw new Error("EACCES")
        if (p === launcherPath) return written[launcherPath]
        throw new Error("ENOENT")
      },
    })

    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(written[launcherPath]).toContain("version-intent.json")
  })

  it("skips on Windows", () => {
    const deps = makeDeps({ platform: "win32" })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.skippedReason).toBe("windows")
  })

  it("updates .zshrc when ~/.ouro-cli/bin is not in PATH and shell is zsh", () => {
    const deps = makeDeps({ shell: "/bin/zsh" })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.shellProfileUpdated).toBe("/home/test/.zshrc")
    expect(appended["/home/test/.zshrc"]).toContain("export PATH=")
    expect(appended["/home/test/.zshrc"]).toContain(".ouro-cli/bin")
    expect(appended["/home/test/.zshrc"]).toContain("# Added by ouro")
  })

  it("updates .bash_profile when shell is bash on macOS", () => {
    const deps = makeDeps({ shell: "/bin/bash", platform: "darwin" })
    const result = installOuroCommand(deps)

    expect(result.shellProfileUpdated).toBe("/home/test/.bash_profile")
    expect(appended["/home/test/.bash_profile"]).toContain("export PATH=")
  })

  it("updates .bashrc when shell is bash on Linux", () => {
    const deps = makeDeps({ shell: "/bin/bash", platform: "linux" })
    const result = installOuroCommand(deps)

    expect(result.shellProfileUpdated).toBe("/home/test/.bashrc")
    expect(appended["/home/test/.bashrc"]).toContain("export PATH=")
  })

  it("updates fish config when shell is fish", () => {
    const deps = makeDeps({ shell: "/usr/bin/fish" })
    const result = installOuroCommand(deps)

    expect(result.shellProfileUpdated).toBe("/home/test/.config/fish/config.fish")
    expect(appended["/home/test/.config/fish/config.fish"]).toContain("set -gx PATH")
  })

  it("does not update shell profile when ~/.ouro-cli/bin is already in PATH", () => {
    const deps = makeDeps({ envPath: "/usr/bin:/home/test/.ouro-cli/bin" })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.pathReady).toBe(true)
    expect(result.shellProfileUpdated).toBeNull()
    expect(Object.keys(appended)).toHaveLength(0)
  })

  it("does not duplicate PATH entry if shell profile already contains binDir", () => {
    const deps = makeDeps({
      readFileSync: () => 'export PATH="/home/test/.ouro-cli/bin:$PATH"',
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.shellProfileUpdated).toBeNull()
  })

  it("handles write failure gracefully", () => {
    const deps = makeDeps({
      writeFileSync: () => { throw new Error("EACCES: permission denied") },
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.skippedReason).toBe("EACCES: permission denied")
  })

  it("fails installation when the atomically installed recovery launcher cannot be verified", () => {
    const launcherPath = "/home/test/.ouro-cli/bin/ouro-launcher.js"
    const deps = makeDeps({
      existsSync: (p) => p === launcherPath,
      readFileSync: (p) => {
        if (p === launcherPath) return "corrupt after rename"
        throw new Error("ENOENT")
      },
    })

    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.skippedReason).toBe("failed to verify installed Ouro recovery launcher")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toBeUndefined()
  })

  it("handles shell profile update failure gracefully", () => {
    const deps = makeDeps({
      appendFileSync: () => { throw new Error("profile write failed") },
    })
    const result = installOuroCommand(deps)

    // Script itself should still be installed even if profile update fails
    expect(result.installed).toBe(true)
    expect(result.shellProfileUpdated).toBeNull()
  })

  it("does not update shell profile when shell is unrecognized", () => {
    const deps = makeDeps({ shell: "/bin/csh" })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.shellProfileUpdated).toBeNull()
  })

  it("does not update shell profile when shell is undefined", () => {
    const deps = makeDeps({ shell: "" })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.shellProfileUpdated).toBeNull()
  })

  it("reports pathReady correctly when already-installed and in PATH", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/home/test/.ouro-cli/bin/ouro-launcher.js",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/home/test/.ouro-cli/bin/ouro-launcher.js") return OURO_RECOVERY_LAUNCHER_SCRIPT
        throw new Error("ENOENT")
      },
      envPath: "/usr/bin:/home/test/.ouro-cli/bin",
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.pathReady).toBe(true)
    expect(result.skippedReason).toBe("already-installed")
  })

  it("reports pathReady false when already-installed but not in PATH", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/home/test/.ouro-cli/bin/ouro-launcher.js",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/home/test/.ouro-cli/bin/ouro-launcher.js") return OURO_RECOVERY_LAUNCHER_SCRIPT
        throw new Error("ENOENT")
      },
      envPath: "/usr/bin",
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.pathReady).toBe(false)
  })

  it("ignores empty PATH segments while diagnosing the managed command", () => {
    const result = diagnoseOuroPath({
      homeDir: "/home/test",
      envPath: `${path.delimiter}/usr/bin`,
      existsSync: () => false,
      readFileSync: () => { throw new Error("ENOENT") },
    })

    expect(result.status).toBe("missing")
  })

  it("reports a PATH shadow when another ouro appears before the managed wrapper", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/home/test/.ouro-cli/bin/ouro-launcher.js" || p === "/opt/homebrew/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/home/test/.ouro-cli/bin/ouro-launcher.js") return OURO_RECOVERY_LAUNCHER_SCRIPT
        if (p === "/opt/homebrew/bin/ouro") return '#!/bin/sh\nexec npx --yes @ouro.bot/cli@0.1.0-alpha.323 "$@"\n'
        throw new Error("ENOENT")
      },
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.pathResolution).toMatchObject({
      status: "shadowed",
      resolvedPath: "/opt/homebrew/bin/ouro",
      expectedPath: "/home/test/.ouro-cli/bin/ouro",
    })
    expect(result.pathResolution?.remediation).toContain("move /home/test/.ouro-cli/bin before /opt/homebrew/bin")
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.ouro_path_shadowed",
      meta: expect.objectContaining({ resolvedPath: "/opt/homebrew/bin/ouro" }),
    }))
  })

  it("repairs a shadowing symlink when it points at a stale global @ouro.bot/cli entrypoint", () => {
    const deps = makeDeps({
      existsSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return true
        if (p === "/home/test/.ouro-cli/bin/ouro-launcher.js") return true
        if (p === "/opt/homebrew/bin/ouro") return !unlinked.includes(p) || p in written
        return false
      },
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/home/test/.ouro-cli/bin/ouro-launcher.js") return OURO_RECOVERY_LAUNCHER_SCRIPT
        if (p === "/opt/homebrew/bin/ouro" && p in written) return written[p]
        if (p === "/opt/homebrew/bin/ouro") return '"use strict"; require("./node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js")\n'
        throw new Error("ENOENT")
      },
      realpathSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro" && p in written) return p
        if (p === "/opt/homebrew/bin/ouro") {
          return "/opt/homebrew/lib/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js"
        }
        return p
      },
      lstatSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro" && !(p in written)) {
          return { isSymbolicLink: () => true } as never
        }
        return { isSymbolicLink: () => false } as never
      },
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.installed).toBe(false)
    expect(result.repairedShadowedLauncherPath).toBe("/opt/homebrew/bin/ouro")
    expect(result.pathResolution).toMatchObject({
      status: "ok",
      resolvedPath: "/opt/homebrew/bin/ouro",
      remediation: null,
    })
    expect(unlinked).toContain("/opt/homebrew/bin/ouro")
    expect(written["/opt/homebrew/bin/ouro"]).toContain("ouro-launcher.js")
    expect(chmoded["/opt/homebrew/bin/ouro"]).toBe(0o755)
  })

  it.each([
    '#!/bin/sh\nexec npx --yes @ouro.bot/cli@0.1.0-alpha.323 "$@"\n',
    'echo ouro.bot@latest',
    'echo ouro.bot@alpha',
    '#!/bin/sh\nexec npx --yes ouro.bot "$@"\n',
    '#!/bin/sh\nENTRY="$HOME/.ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js"\nexec node "$ENTRY" "$@"\n',
  ])("repairs an Ouro-owned shadow launcher based on legacy content signature: %s", (shadowContent) => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/usr/local/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/usr/local/bin/ouro" && p in written) return written[p]
        if (p === "/usr/local/bin/ouro") return shadowContent
        throw new Error("ENOENT")
      },
      realpathSync: (p) => {
        if (p === "/usr/local/bin/ouro" && p in written) return p
        throw new Error("EINVAL")
      },
      envPath: "/usr/local/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.repairedShadowedLauncherPath).toBe("/usr/local/bin/ouro")
    expect(result.pathResolution?.status).toBe("ok")
    expect(written["/usr/local/bin/ouro"]).toContain("ouro-launcher.js")
  })

  it("stays calm when the shadowed launcher disappears before repair runs", () => {
    let shadowChecks = 0
    const deps = makeDeps({
      existsSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return true
        if (p === "/usr/local/bin/ouro") {
          shadowChecks += 1
          return shadowChecks === 1
        }
        return false
      },
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/usr/local/bin/ouro") return '#!/bin/sh\nexec npx --yes @ouro.bot/cli@0.1.0-alpha.323 "$@"\n'
        throw new Error("ENOENT")
      },
      envPath: "/usr/local/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.pathResolution?.status).toBe("shadowed")
    expect(result.repairedShadowedLauncherPath).toBeNull()
  })

  it("keeps warning when the shadowed launcher cannot be identified as Ouro-owned", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/opt/homebrew/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        throw new Error("EACCES")
      },
      realpathSync: () => { throw new Error("EINVAL") },
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.repairedShadowedLauncherPath).toBeNull()
    expect(result.pathResolution?.status).toBe("shadowed")
    expect(written["/opt/homebrew/bin/ouro"]).toBeUndefined()
  })

  it("keeps warning when a readable shadowed launcher has non-Ouro content", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/opt/homebrew/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/opt/homebrew/bin/ouro") return '#!/bin/sh\necho "hello from a different launcher"\n'
        throw new Error("ENOENT")
      },
      realpathSync: () => { throw new Error("EINVAL") },
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.repairedShadowedLauncherPath).toBeNull()
    expect(result.pathResolution?.status).toBe("shadowed")
    expect(written["/opt/homebrew/bin/ouro"]).toBeUndefined()
  })

  it("keeps warning when repairing an owned shadowed launcher fails", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/opt/homebrew/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/opt/homebrew/bin/ouro") return '#!/bin/sh\nexec npx --yes @ouro.bot/cli@0.1.0-alpha.323 "$@"\n'
        throw new Error("ENOENT")
      },
      realpathSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro") {
          return "/opt/homebrew/lib/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js"
        }
        return p
      },
      writeFileSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro") throw new Error("EPERM")
        written[p] = CORRECT_CONTENT
      },
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.repairedShadowedLauncherPath).toBeNull()
    expect(result.pathResolution?.status).toBe("shadowed")
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.ouro_path_shadow_repair_error",
      meta: expect.objectContaining({ shadowPath: "/opt/homebrew/bin/ouro", error: "EPERM" }),
    }))
  })

  it("records non-Error shadow-repair failures without crashing", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro" || p === "/opt/homebrew/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/opt/homebrew/bin/ouro") return '#!/bin/sh\nexec npx --yes @ouro.bot/cli@0.1.0-alpha.323 "$@"\n'
        throw new Error("ENOENT")
      },
      realpathSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro") {
          return "/opt/homebrew/lib/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js"
        }
        return p
      },
      writeFileSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro") throw "nope"
        written[p] = CORRECT_CONTENT
      },
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.repairedShadowedLauncherPath).toBeNull()
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.ouro_path_shadow_repair_error",
      meta: expect.objectContaining({ shadowPath: "/opt/homebrew/bin/ouro", error: "nope" }),
    }))
  })

  it("reports a PATH shadow after installing the managed wrapper", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/opt/homebrew/bin/ouro",
      readFileSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro") return '#!/bin/sh\nexec npx --yes @ouro.bot/cli@0.1.0-alpha.323 "$@"\n'
        throw new Error("ENOENT")
      },
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin:/usr/bin",
    })

    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.pathResolution?.status).toBe("shadowed")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("ouro-launcher.js")
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.ouro_path_shadowed",
      meta: expect.objectContaining({ resolvedPath: "/opt/homebrew/bin/ouro" }),
    }))
  })

  it("treats a compatible earlier wrapper as healthy", () => {
    const result = diagnoseOuroPath({
      homeDir: "/home/test",
      envPath: "/opt/homebrew/bin:/home/test/.ouro-cli/bin",
      existsSync: (p) => p === "/opt/homebrew/bin/ouro" || p === "/home/test/.ouro-cli/bin/ouro",
      readFileSync: (p) => {
        if (p === "/opt/homebrew/bin/ouro") return CORRECT_CONTENT
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        throw new Error("ENOENT")
      },
    })

    expect(result).toMatchObject({
      status: "ok",
      resolvedPath: "/opt/homebrew/bin/ouro",
      expectedPath: "/home/test/.ouro-cli/bin/ouro",
      remediation: null,
    })
  })

  it("returns a concrete remediation when ouro is missing from PATH", () => {
    const result = diagnoseOuroPath({
      homeDir: "/home/test",
      envPath: "/usr/bin:/bin",
      existsSync: () => false,
      readFileSync: () => { throw new Error("ENOENT") },
    })

    expect(result.status).toBe("missing")
    expect(result.detail).toContain("PATH does not resolve ouro")
    expect(result.remediation).toContain("add /home/test/.ouro-cli/bin to PATH")
  })

  it("works on linux platform", () => {
    const deps = makeDeps({ platform: "linux" })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.scriptPath).toBe("/home/test/.ouro-cli/bin/ouro")
  })
})

describe("installOuroCommand — versioned CLI layout", () => {
  let written: Record<string, string>
  let appended: Record<string, string>
  let chmoded: Record<string, number>
  let mkdirCalls: string[]
  let ensureCliLayoutCalls: number

  const CORRECT_CONTENT = OURO_WRAPPER_SCRIPT

  function makeDeps(overrides: Partial<OuroPathInstallerDeps> = {}): OuroPathInstallerDeps {
    written = {}
    appended = {}
    chmoded = {}
    mkdirCalls = []
    ensureCliLayoutCalls = 0
    return {
      homeDir: "/home/test",
      platform: "darwin",
      existsSync: () => false,
      mkdirSync: (p) => { mkdirCalls.push(p) },
      writeFileSync: (p, data) => { written[p] = typeof data === "string" ? data : "" },
      readFileSync: () => { throw new Error("ENOENT") },
      appendFileSync: (p, data) => { appended[p] = (appended[p] ?? "") + data },
      chmodSync: (p, mode) => { chmoded[p] = typeof mode === "number" ? mode : 0 },
      ensureCliLayout: () => { ensureCliLayoutCalls++ },
      renameSync: (oldPath, newPath) => {
        if (oldPath in written) {
          written[newPath] = written[oldPath]
          delete written[oldPath]
        }
      },
      envPath: "/usr/bin:/usr/local/bin",
      shell: "/bin/zsh",
      ...overrides,
    }
  }

  beforeEach(() => {
    vi.clearAllMocks()
  })

  it("installs wrapper script to ~/.ouro-cli/bin/ouro with recovery-launcher content", () => {
    const deps = makeDeps()
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.scriptPath).toBe("/home/test/.ouro-cli/bin/ouro")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("#!/bin/sh")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("$HOME/.ouro-cli/bin/ouro-launcher.js")
    expect(written["/home/test/.ouro-cli/bin/ouro-launcher.js"]).toContain("version-intent.json")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).not.toContain("exec npx")
  })

  it("adds ~/.ouro-cli/bin to PATH in shell profile", () => {
    const deps = makeDeps()
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.shellProfileUpdated).toBe("/home/test/.zshrc")
    expect(appended["/home/test/.zshrc"]).toContain(".ouro-cli/bin")
    expect(appended["/home/test/.zshrc"]).toContain("# Added by ouro")
  })

  it("repairs stale ~/.local/bin/ouro when it exists with old content", () => {
    const staleOldContent = '#!/bin/sh\nexec npx --yes @ouro.bot/cli "$@"\n'
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.local/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.local/bin/ouro") return staleOldContent
        throw new Error("ENOENT")
      },
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.repairedOldLauncher).toBe(true)
    // Both modern and old paths get the correct wrapper
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("ouro-launcher.js")
    expect(written["/home/test/.local/bin/ouro"]).toContain("ouro-launcher.js")
  })

  it("does not repair old launcher when it already has correct content", () => {
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.local/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.local/bin/ouro") return CORRECT_CONTENT
        throw new Error("ENOENT")
      },
    })
    const result = installOuroCommand(deps)

    expect(result.repairedOldLauncher).toBe(false)
    // Old path should NOT be written to since it's already current
    expect(written["/home/test/.local/bin/ouro"]).toBeUndefined()
  })

  it("continues modern install even if old launcher repair fails", () => {
    let writeCount = 0
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.local/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.local/bin/ouro") return "stale"
        throw new Error("ENOENT")
      },
      writeFileSync: (p, data) => {
        // Fail on the old path write, succeed on the modern path write
        if (p === "/home/test/.local/bin/ouro") {
          throw new Error("EACCES")
        }
        writeCount++
        written[p] = typeof data === "string" ? data : ""
      },
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(result.repairedOldLauncher).toBe(false)
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("ouro-launcher.js")
  })

  it("sets repairedOldLauncher to false when no old launcher exists", () => {
    const deps = makeDeps()
    const result = installOuroCommand(deps)

    expect(result.repairedOldLauncher).toBe(false)
  })

  it("repairs stale npx wrapper with new recovery-launcher content", () => {
    const staleContent = '#!/bin/sh\nexec npx --prefer-online --yes @ouro.bot/cli@latest "$@"\n'
    const deps = makeDeps({
      existsSync: (p) => p === "/home/test/.ouro-cli/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return staleContent
        throw new Error("ENOENT")
      },
    })
    const result = installOuroCommand(deps)

    expect(result.installed).toBe(true)
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toContain("ouro-launcher.js")
    expect(written["/home/test/.ouro-cli/bin/ouro"]).not.toContain("exec npx")
  })

  it("calls ensureCliLayout to create directory structure", () => {
    const deps = makeDeps()
    installOuroCommand(deps)

    expect(ensureCliLayoutCalls).toBe(1)
  })

  it("repairs old launcher AND skips modern install when modern is already current", () => {
    const staleOldContent = '#!/bin/sh\nexec npx ouro.bot@latest "$@"\n'
    const deps = makeDeps({
      existsSync: (p) =>
        p === "/home/test/.ouro-cli/bin/ouro"
        || p === "/home/test/.ouro-cli/bin/ouro-launcher.js"
        || p === "/home/test/.local/bin/ouro",
      readFileSync: (p) => {
        if (p === "/home/test/.ouro-cli/bin/ouro") return CORRECT_CONTENT
        if (p === "/home/test/.ouro-cli/bin/ouro-launcher.js") return OURO_RECOVERY_LAUNCHER_SCRIPT
        if (p === "/home/test/.local/bin/ouro") return staleOldContent
        throw new Error("ENOENT")
      },
    })
    const result = installOuroCommand(deps)

    // Modern was already current → not "installed"
    expect(result.installed).toBe(false)
    expect(result.skippedReason).toBe("already-installed")
    // But old launcher was still repaired
    expect(result.repairedOldLauncher).toBe(true)
    expect(written["/home/test/.local/bin/ouro"]).toContain("ouro-launcher.js")
    // Modern path was NOT rewritten
    expect(written["/home/test/.ouro-cli/bin/ouro"]).toBeUndefined()
  })
})

describe("refreshInstalledLauncher", () => {
  const OLD = "#!/usr/bin/env node\n// an older release's launcher\n"
  let homeDir: string
  let runningFrom: string
  let launcher: string

  beforeEach(() => {
    vi.mocked(emitNervesEvent).mockClear()
    homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-launcher-refresh-"))
    runningFrom = path.join(homeDir, ".ouro-cli", "versions", "2.0.0", "dist")
    launcher = path.join(homeDir, ".ouro-cli", "bin", "ouro-launcher.js")
    fs.mkdirSync(runningFrom, { recursive: true })
    fs.mkdirSync(path.dirname(launcher), { recursive: true })
  })
  afterEach(() => { fs.rmSync(homeDir, { recursive: true, force: true }) })

  it("puts the running version's launcher where an update left an older one", () => {
    fs.writeFileSync(launcher, OLD, { mode: 0o755 })

    expect(refreshInstalledLauncher({ homeDir, runningFrom })).toBe(true)
    expect(fs.readFileSync(launcher, "utf8")).toBe(OURO_RECOVERY_LAUNCHER_SCRIPT)
    expect(fs.readdirSync(path.dirname(launcher))).toEqual(["ouro-launcher.js"])
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "daemon.ouro_launcher_refreshed" }))

    expect(refreshInstalledLauncher({ homeDir, runningFrom })).toBe(false)
  })

  it("leaves the launcher alone for a daemon that runs from anywhere else, and makes none where there is none", () => {
    expect(refreshInstalledLauncher({ homeDir, runningFrom })).toBe(false)
    expect(fs.existsSync(launcher)).toBe(false)

    fs.writeFileSync(launcher, OLD)
    expect(refreshInstalledLauncher({ homeDir, runningFrom: homeDir })).toBe(false)
    expect(fs.readFileSync(launcher, "utf8")).toBe(OLD)
  })

  it("keeps the old launcher and says so when it cannot write the new one", () => {
    fs.writeFileSync(launcher, OLD)
    // Something in the way of the new file fails the write on every platform, for root too.
    fs.mkdirSync(`${launcher}.next-${process.pid}`)
    fs.writeFileSync(path.join(`${launcher}.next-${process.pid}`, "x"), "")

    expect(refreshInstalledLauncher({ homeDir, runningFrom })).toBe(false)
    expect(fs.readFileSync(launcher, "utf8")).toBe(OLD)
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ level: "warn", event: "daemon.ouro_launcher_refresh_failed" }))
  })
})
