// `ouro clone` with a real git remote: how it hands an ouro-v2 agent to `ouro-v2 clone`, and what each failure exits with.
import { execFileSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

vi.mock("../../../heart/machine-identity", async (original) => ({ ...await original<object>(), loadOrCreateMachineIdentity: vi.fn() }))

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { storeVaultUnlockSecret } from "../../../repertoire/vault-unlock"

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
  const runV2Command = vi.fn(async (): Promise<number | null> => 0)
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
    runV2Command,
    promptInput,
    canAskPerson: () => false,
    ...over,
  } as unknown as OuroCliDeps
  return { done: runOuroCli(args, deps), out, setExitCode, runV2Command, promptInput, startDaemonProcess }
}

const VAULT = { email: "ada@example.com", serverUrl: "https://vault.example.com" }
const bundle = () => path.join(home, "AgentBundles", "ada.ouro")

describe("ouro clone for an agent on ouro-v2", () => {
  it("hands the fetched bundle to ouro-v2, asks nothing, starts nothing on v1 and passes on how it ended", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED, vault: VAULT })
    const { done, out, setExitCode, promptInput, startDaemonProcess } = run(["clone", remote], { runV2Command: vi.fn(async () => 3) })
    await done
    expect(git(bundle(), "status", "--porcelain")).toBe("")
    expect(out.join("\n")).not.toMatch(/next steps/i)
    expect(promptInput).not.toHaveBeenCalled()
    expect(startDaemonProcess).not.toHaveBeenCalled()
    expect(setExitCode).toHaveBeenCalledWith(3)
  })

  it("knows an agent on ouro-v2 by its notes on the remote when git doesn't carry the file that says so", async () => {
    publish({ version: 2, enabled: true }, { runtimeVersion: "1" })
    git(home, `--git-dir=${remote}`, "update-ref", "refs/ouro/copies/machine_old", "main")
    const { done, runV2Command } = run(["clone", remote])
    await done
    expect(runV2Command).toHaveBeenCalledWith("clone", ["clone", remote, "--agent", "ada"])
    // Until ouro-v2 has run it here, only this keeps v1 from taking it for its own.
    expect(JSON.parse(fs.readFileSync(path.join(bundle(), "bundle-meta.json"), "utf-8"))).toEqual({ runtimeVersion: "1", engine: "rust-v2" })
  })

  it("has the person at the terminal unlock a locked vault first, and goes on when run again after a stop", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED, vault: VAULT })
    const promptSecret = vi.fn(async () => { throw new Error("no secret") })
    const stopped = run(["clone", remote], { promptSecret, canAskPerson: () => true })
    await expect(stopped.done).rejects.toThrow("no secret")
    expect(stopped.runV2Command).not.toHaveBeenCalled()
    expect(fs.existsSync(bundle())).toBe(true)

    storeVaultUnlockSecret({ agentName: "ada", ...VAULT }, "Secret-word-1", { homeDir: home, store: "plaintext-file" })
    vi.stubEnv("OURO_VAULT_UNLOCK_STORE", "plaintext-file")
    const again = run(["clone", `${remote}/`], { promptSecret, canAskPerson: () => true })
    await again.done
    vi.unstubAllEnvs()
    expect(promptSecret).toHaveBeenCalledTimes(1)
    expect(again.runV2Command).toHaveBeenCalledWith("clone", ["clone", `${remote}/`, "--agent", "ada"])
  })

  it("says what to do when ouro-v2 is missing or too old", async () => {
    publish({ version: 2, enabled: true, sync: SYNCED })
    await expect(run(["clone", remote], { runV2Command: async () => null }).done).rejects.toThrow("it is here but can't start")
    const { done, out, setExitCode } = run(["clone", remote], { runV2Command: async () => 2 })
    await done
    expect(out.join("\n")).toContain("ouro-v2 update")
    expect(setExitCode).toHaveBeenCalledWith(2)
  })

  it("leaves a folder from the same remote alone when the agent is on v1", async () => {
    publish({ version: 2, enabled: true }, {})
    git(home, "clone", "-q", remote, bundle())
    const { done, runV2Command } = run(["clone", remote])
    expect(await done).toContain("already exists")
    expect(runV2Command).not.toHaveBeenCalled()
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
  it("never shows the token in the remote's address", async () => {
    const { done } = run(["clone", "http://me:s3cret@127.0.0.1:1/ada.git"])
    const said = await done
    expect(said).toContain("http://127.0.0.1:1/ada.git")
    expect(said).not.toContain("s3cret")
  })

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
