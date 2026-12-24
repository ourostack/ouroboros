// `ouro clone` with a real git remote: what a cloned ouro-v2 agent is told to do next, and what each failure exits with.
import { execFileSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

vi.mock("../../../heart/machine-identity", async (original) => ({ ...await original<object>(), loadOrCreateMachineIdentity: vi.fn() }))

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

const SYNCED = { enabled: true, remote: "origin", branch: "main" }
let home = ""
let remote = ""

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-clone-"))
  remote = path.join(home, "ada.ouro.git")
})
afterEach(() => fs.rmSync(home, { recursive: true, force: true }))

function git(cwd: string, ...args: string[]): string {
  return execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "core.autocrlf=false", ...args], { cwd, stdio: "pipe" }).toString()
}

function publish(agentJson: object, meta: object = { engine: "rust-v2" }): void {
  const source = path.join(home, "source")
  fs.mkdirSync(source)
  fs.writeFileSync(path.join(source, "agent.json"), JSON.stringify(agentJson))
  fs.writeFileSync(path.join(source, "bundle-meta.json"), JSON.stringify(meta))
  git(source, "init", "-q", "-b", "main")
  git(source, "add", "-A")
  git(source, "commit", "-q", "-m", "agent")
  git(home, "clone", "-q", "--bare", source, remote)
}

function run(args: string[], over: Partial<OuroCliDeps> = {}) {
  const out: string[] = []
  const setExitCode = vi.fn()
  const captureV2Command = vi.fn(async () => ({ exitCode: 0, stdout: "ada: running", stderr: "" }))
  const promptInput = vi.fn(async () => "n")
  const startDaemonProcess = vi.fn()
  const deps = {
    socketPath: path.join(home, "none.sock"),
    homeDir: home,
    bundlesRoot: path.join(home, "AgentBundles"),
    writeStdout: (text: string) => { out.push(text) },
    setExitCode,
    checkSocketAlive: async () => false,
    sendCommand: vi.fn(),
    startDaemonProcess,
    captureV2Command,
    promptInput,
    canAskPerson: () => false,
    ...over,
  } as unknown as OuroCliDeps
  return { done: runOuroCli(args, deps), out, setExitCode, captureV2Command, promptInput, startDaemonProcess }
}

describe("ouro clone for an agent on ouro-v2", () => {
  it("names the next steps that work there, asks nothing without a terminal, and pushes nothing when sync was already on", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED, vault: { email: "ada@example.com" } })
    const { done, out, setExitCode, promptInput } = run(["clone", remote])
    await done
    const text = out.join("\n")
    expect(text).toContain("ada runs on ouro-v2. Next steps:\n  ouro vault unlock --agent ada\n  ouro auth verify --agent ada")
    expect(text).toContain("ouro up --agent ada\n  ouro chat ada")
    expect(text).not.toMatch(/provider refresh|bundle sync:/)
    expect(promptInput).not.toHaveBeenCalled()
    expect(setExitCode).not.toHaveBeenCalled()
    expect(git(path.join(home, "AgentBundles", "ada.ouro"), "status", "--porcelain")).toBe("")
  })

  it("starts that agent through ouro-v2 when the person says yes", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED })
    const promptInput = vi.fn(async (question: string) => question.includes("Start ada now?") ? "y" : "n")
    const { done, captureV2Command, startDaemonProcess } = run(["clone", remote], { promptInput, canAskPerson: () => true })
    await done
    expect(captureV2Command).toHaveBeenCalledWith(["up", "--bundle", path.join(home, "AgentBundles", "ada.ouro")])
    expect(startDaemonProcess).not.toHaveBeenCalled()
  })

  it("leaves out unlocking a vault the agent doesn't have", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED })
    const { done, out } = run(["clone", remote])
    await done
    expect(out.join("\n")).toContain("Next steps:\n  ouro auth verify --agent ada")
  })
})

describe("an agent that syncs a branch other than the remote's default", () => {
  it("is cloned onto that branch, so sync pushes its own history there", async () => {
    publish({ version: 2, enabled: true, sync: { ...SYNCED, branch: "trunk" } })
    git(home, `--git-dir=${remote}`, "branch", "trunk", "main")
    const { done, setExitCode } = run(["clone", remote])
    await done
    expect(git(path.join(home, "AgentBundles", "ada.ouro"), "status", "--branch", "--porcelain").trim()).toBe("## trunk...origin/trunk")
    expect(setExitCode).not.toHaveBeenCalled()
  })

  it("keeps nothing when the remote doesn't have it", async () => {
    publish({ version: 2, enabled: true, sync: { ...SYNCED, branch: "trunk" } })
    const { done, setExitCode } = run(["clone", remote])
    expect(await done).toContain("syncs the branch trunk, and the remote has no such branch")
    expect(setExitCode).toHaveBeenCalledWith(1)
    expect(fs.existsSync(path.join(home, "AgentBundles", "ada.ouro"))).toBe(false)
  })
})

describe("a clone that fails", () => {
  it.each([
    ["the folder is taken", () => { fs.mkdirSync(path.join(home, "AgentBundles", "ada.ouro"), { recursive: true }) }, "already exists"],
    ["the remote isn't there", () => {}, "could not reach remote"],
  ])("exits 1 when %s", async (_name, prepare, says) => {
    prepare()
    const { done, setExitCode } = run(["clone", remote])
    expect(await done).toContain(says)
    expect(setExitCode).toHaveBeenCalledWith(1)
  })
})
