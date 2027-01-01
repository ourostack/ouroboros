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

  /** As a copy of ouro-v2 on another machine leaves it. */
  function noted(): void {
    git(remote, "update-ref", "refs/ouro/copies/m1", git(remote, "rev-parse", "HEAD").trim())
  }
  const knowsClone = vi.fn(async () => ({ exitCode: 0, stdout: '{"commands":[{"name":"clone"}]}', stderr: "" }))

  it("has ouro-v2 bring one its copies left word of, and exits as it did", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED })
    noted()
    const runV2Command = vi.fn(async () => 3)
    const { done, setExitCode } = run(["clone", remote, "--stopped-there"], { captureV2Command: knowsClone, runV2Command })
    expect(await done).toBe("")
    expect(runV2Command.mock.calls).toEqual([["clone", ["clone", remote, "--agent", "ada", "--stopped-there"], { aboutAgent: "ada" }]])
    expect(setExitCode).toHaveBeenCalledWith(3)
    expect(fs.existsSync(path.join(home, "AgentBundles", "ada.ouro"))).toBe(false)
  })

  it("lets ouro-v2 go on with one an earlier try left here", async () => {
    const bundle = path.join(home, "AgentBundles", "ada.ouro")
    fs.mkdirSync(bundle, { recursive: true })
    fs.writeFileSync(path.join(bundle, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
    const runV2Command = vi.fn(async () => 0)
    const { done, setExitCode } = run(["clone", remote], { captureV2Command: knowsClone, runV2Command })
    await done
    expect(runV2Command).toHaveBeenCalledOnce()
    expect(setExitCode).not.toHaveBeenCalled()
  })

  it("has ouro-v2 start afresh with one whose sync is off, which leaves no word, so it can tell whether another copy would answer", async () => {
    publish({ version: 2, enabled: true, sync: { enabled: false } })
    const bundle = path.join(home, "AgentBundles", "bo.ouro")
    const runV2Command = vi.fn(async () => { expect(fs.existsSync(bundle)).toBe(false); return 1 })
    await run(["clone", remote, "--agent", "bo"], { captureV2Command: knowsClone, runV2Command }).done
    expect(runV2Command).toHaveBeenCalledWith("clone", ["clone", remote, "--agent", "bo"], { aboutAgent: "bo" })
    expect(git(remote, "show", "main:agent.json")).toContain('"enabled":false')
  })

  it("clones it itself when this ouro-v2 is too old to, and keeps nothing for --stopped-there it can't pass on", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED })
    noted()
    const runV2Command = vi.fn(async () => 0)
    const { done, out } = run(["clone", remote], { runV2Command })
    await done
    expect(runV2Command).not.toHaveBeenCalled()
    expect(out.join("\n")).toContain("ada runs on ouro-v2. Next steps:")
    const old = run(["clone", remote, "--agent", "bo", "--stopped-there"])
    await old.done
    expect(old.out.join("\n")).toContain("the ouro-v2 here is too old to take it: run ouro update first. Nothing was kept here.")
    expect(fs.existsSync(path.join(home, "AgentBundles", "bo.ouro"))).toBe(false)
  })

  it.each([["left word of", true], ["whose sync is off", false]])("installs ouro-v2 first on a new computer, for one %s", async (_which, word) => {
    publish({ version: 2, enabled: true, sync: word ? SYNCED : { enabled: false } })
    if (word) noted()
    const bundle = path.join(home, "AgentBundles", "ada.ouro")
    let here = false
    const over = {
      captureV2Command: vi.fn(async () => here ? { exitCode: 0, stdout: '{"name":"clone"}', stderr: "" } : null),
      runV2Command: vi.fn(async () => 0),
    }
    const offline = async () => { throw new Error("no network") }
    await expect(run(["clone", remote], { ...over, installOuroV2: offline }).done).rejects.toThrow("couldn't be installed, so ada isn't here yet: no network.\nTry again")
    expect(fs.existsSync(bundle)).toBe(false)
    const { done, out } = run(["clone", remote], { ...over, installOuroV2: async () => { here = true } })
    await done
    expect(out.join("\n")).toContain("Installing what runs agents here")
    expect(over.runV2Command.mock.calls).toEqual([["clone", ["clone", remote, "--agent", "ada"], { aboutAgent: "ada" }]])
  })

  it("installs no second ouro-v2 beside the one an agent here runs from, kept somewhere else", async () => {
    publish({ version: 2, enabled: true, sync: { enabled: false } })
    const bo = path.join(home, "AgentBundles", "bo.ouro")
    fs.mkdirSync(path.join(bo, "state"), { recursive: true })
    fs.writeFileSync(path.join(bo, "agent.json"), JSON.stringify({ version: 2, enabled: true }))
    fs.writeFileSync(path.join(bo, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
    fs.writeFileSync(path.join(bo, "state", "daemon.json"), JSON.stringify({ pid: process.pid }))
    const installOuroV2 = vi.fn()
    await expect(run(["clone", remote], { captureV2Command: vi.fn(async () => null), installOuroV2 }).done).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("add its folder to PATH instead") })
    expect(installOuroV2).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(home, "AgentBundles", "ada.ouro"))).toBe(false)
  })

  it("refuses --stopped-there for an agent on v1", async () => {
    publish({ version: 2, enabled: true }, {})
    const { done, out } = run(["clone", remote, "--stopped-there"], { captureV2Command: knowsClone })
    await done
    expect(out.join("\n")).toContain("--stopped-there is for an agent on ouro-v2, and nothing in ")
    expect(fs.existsSync(path.join(home, "AgentBundles", "ada.ouro"))).toBe(false)
  })

  it("still offers Claude Code to somebody at a terminal, once the agent runs", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED })
    noted()
    const promptInput = vi.fn(async () => "n")
    const over = { captureV2Command: knowsClone, promptInput, canAskPerson: () => true }
    await run(["clone", remote], { ...over, runV2Command: vi.fn(async () => 1) }).done
    expect(promptInput).not.toHaveBeenCalled()
    await run(["clone", remote], { ...over, runV2Command: vi.fn(async () => 3) }).done
    expect(promptInput.mock.calls).toEqual([["\nSet up Claude Code integration? (y/n): "]])
  })

  it("lets ouro-v2's own failure through when it can't say what ended it", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED })
    noted()
    const { done, setExitCode } = run(["clone", remote], { captureV2Command: knowsClone, runV2Command: vi.fn(async () => null) })
    await done
    expect(setExitCode).toHaveBeenCalledWith(1)
  })

  it("keeps a token in the address out of what it says", async () => {
    const { done, out } = run(["clone", "https://me:s3cret@127.0.0.1:1/ada.ouro.git"])
    await done
    expect(out.join("\n")).toContain("https://127.0.0.1:1/ada.ouro.git")
    expect(out.join("\n")).not.toContain("s3cret")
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
