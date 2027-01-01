// `ouro auth`, `provider refresh` and `connect providers` for an agent that runs on ouro-v2.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { runV2Command } from "../../../heart/daemon/v2-daemon"

const roots: string[] = []
const LANES = { version: 2, enabled: true, outward: { provider: "anthropic", model: "m" }, inner: { provider: "anthropic", model: "m" } }
const VAULT = { vault: { email: "b@ouro.bot", serverUrl: "https://vault.ouroboros.bot" } }

/** A temporary home whose agents run on the engine named. */
function home(agents: Record<string, "v1" | "v2">): string {
  const bundlesRoot = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-commands-")), "AgentBundles")
  roots.push(path.dirname(bundlesRoot))
  fs.mkdirSync(bundlesRoot)
  for (const [agent, engine] of Object.entries(agents)) {
    const root = path.join(bundlesRoot, `${agent}.ouro`)
    fs.mkdirSync(root)
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify(engine === "v2" ? LANES : { ...LANES, ...VAULT }))
    if (engine === "v2") fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  }
  return bundlesRoot
}

function cli(bundlesRoot: string, over: Partial<OuroCliDeps> = {}) {
  const deps = {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot,
    sendCommand: vi.fn(async () => ({ ok: true })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => ""),
    canAskPerson: () => false,
    setExitCode: vi.fn(),
    runV2Command: vi.fn(async (_name: string, _args: string[]): Promise<number | null> => 0),
    ...over,
  }
  const run = async (...args: string[]) => {
    const gated = gateCommandArgs(args, false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  return { deps, run }
}

afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

describe("signing an ouro-v2 agent in", () => {
  const bundle = (bundlesRoot: string, agent = "slugger") => ["--bundle", path.join(bundlesRoot, `${agent}.ouro`)]
  const stored = (provider: string, bundlesRoot: string, input: string) =>
    ["auth", ["auth", "--provider", provider, "--credential-stdin", ...bundle(bundlesRoot)], { input }]
  function setLanes(bundlesRoot: string, outward: string, inner: string, more: object = {}): void {
    const lane = (provider: string) => ({ provider, model: "m" })
    fs.writeFileSync(path.join(bundlesRoot, "slugger.ouro", "agent.json"), JSON.stringify({ ...LANES, outward: lane(outward), inner: lane(inner), ...more }))
  }
  const refreshed = (bundlesRoot: string, provider: string) => ["auth", ["auth", "--provider", provider, "--from-vault", ...bundle(bundlesRoot)]]
  // A key ouro has just saved in the vault is the newest, so it replaces the one ouro-v2 holds.
  const fromVault = (bundlesRoot: string, provider = "github-copilot") => provider === "github-copilot"
    ? refreshed(bundlesRoot, provider)
    : ["auth", ["auth", "--provider", provider, "--from-vault", "--replace", ...bundle(bundlesRoot)]]

  it("saves a Copilot sign-in in the vault whole, then has ouro-v2 take it from there", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, "github-copilot", "github-copilot", VAULT)
    const signedIn = { githubToken: "gho_synthetic", baseUrl: "https://copilot.example.test", accountPool: "kept" }
    const order: string[] = []
    const storeAuthCredentials = vi.fn(async () => { order.push("vault") })
    const { deps, run } = cli(bundlesRoot, {
      collectAuthCredentials: vi.fn(async () => signedIn as never),
      storeAuthCredentials,
      runV2Command: vi.fn(async () => { order.push("ouro-v2"); return 0 }),
    })
    await run("auth", "--agent", "slugger")
    expect(storeAuthCredentials.mock.calls).toEqual([["slugger", "github-copilot", signedIn]])
    expect(deps.runV2Command.mock.calls).toEqual([fromVault(bundlesRoot)])
    expect(order).toEqual(["vault", "ouro-v2"])
  })

  it.each([
    ["anthropic", { apiKey: "k" }],
    ["openai-codex", { apiKey: "k" }],
    ["minimax", { apiKey: "k" }],
  ])("saves the %s key once and has ouro-v2 read it without a second write", async (provider, saved) => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, provider, provider, VAULT)
    const storeAuthCredentials = vi.fn(async () => undefined)
    const { deps, run } = cli(bundlesRoot, { storeAuthCredentials, promptSecret: async () => "k", canAskPerson: () => true })
    await run("auth", "--agent", "slugger")
    expect(storeAuthCredentials.mock.calls).toEqual([["slugger", provider, saved]])
    expect(deps.runV2Command.mock.calls).toEqual([fromVault(bundlesRoot, provider)])
    expect(deps.writeStdout).not.toHaveBeenCalled()
  })

  it("still signs in on this machine when the vault is locked, and says the vault has no copy", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, "github-copilot", "github-copilot", VAULT)
    const { deps, run } = cli(bundlesRoot, {
      collectAuthCredentials: vi.fn(async () => ({ githubToken: "gho_synthetic" })),
      storeAuthCredentials: vi.fn(async () => { throw new Error("the vault is locked") }),
    })
    await run("auth", "--agent", "slugger")
    expect(deps.runV2Command.mock.calls).toEqual([stored("github-copilot", bundlesRoot, JSON.stringify({ githubToken: "gho_synthetic" }))])
    expect(deps.writeStdout).toHaveBeenLastCalledWith(expect.stringMatching(/couldn't save this credential in slugger's vault: the vault is locked\nUnless ouro-v2 saved a copy there just now, once the vault opens \(ouro vault unlock --agent slugger\)/))
  })

  it.each([
    ["is only in the vault", async () => undefined, /^The credential is saved in slugger's vault, but ouro-v2 couldn't keep it on this machine\. Once that is fixed, run: ouro auth --agent slugger --provider minimax$/],
    ["was saved nowhere", async () => { throw new Error("the vault is locked") }, /couldn't save this credential in slugger's vault: the vault is locked\nOnce the vault opens/],
  ])("says so when ouro-v2 fails and the credential %s", async (_where, storeAuthCredentials, said) => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, "minimax", "minimax", VAULT)
    const setExitCode = vi.fn()
    const { deps, run } = cli(bundlesRoot, { storeAuthCredentials, setExitCode, promptSecret: async () => "k", canAskPerson: () => true, runV2Command: vi.fn(async () => 1) })
    await run("auth", "--agent", "slugger")
    expect(setExitCode).toHaveBeenCalledWith(1)
    expect(deps.writeStdout).toHaveBeenLastCalledWith(expect.stringMatching(said))
  })

  it.each([
    ["minimax", { apiKey: "k" }, "k"],
    ["github-copilot", { githubToken: "gho_synthetic" }, JSON.stringify({ githubToken: "gho_synthetic" })],
  ])("hands %s over directly when ouro-v2 can't read the vault ouro saved it in", async (provider, credentials, input) => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, provider, provider, VAULT)
    const setExitCode = vi.fn()
    const { deps, run } = cli(bundlesRoot, {
      storeAuthCredentials: async () => undefined, setExitCode, promptSecret: async () => "k", canAskPerson: () => true,
      collectAuthCredentials: vi.fn(async () => credentials),
      runV2Command: vi.fn(async (_name: string, args: string[]) => args.includes("--from-vault") ? 1 : 0),
    })
    await run("auth", "--agent", "slugger")
    expect(deps.runV2Command.mock.calls).toEqual([fromVault(bundlesRoot, provider), stored(provider, bundlesRoot, input)])
    expect(setExitCode).not.toHaveBeenCalled()
    expect(deps.writeStdout).toHaveBeenLastCalledWith("ouro-v2 couldn't use the copy in slugger's vault, so ouro is giving it the credential directly.")
  })

  it("counts a credential the vault took but couldn't read back as saved", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, "github-copilot", "github-copilot", VAULT)
    const { deps, run } = cli(bundlesRoot, {
      collectAuthCredentials: vi.fn(async () => ({ githubToken: "gho_synthetic" })),
      storeAuthCredentials: async () => { throw Object.assign(new Error("credential stored in vault, but"), { stored: true }) },
    })
    await run("auth", "--agent", "slugger")
    expect(deps.runV2Command.mock.calls).toEqual([fromVault(bundlesRoot)])
    expect(deps.writeStdout).not.toHaveBeenCalledWith(expect.stringContaining("couldn't save"))
  })

  it("says where the credential is when ouro-v2 is missing after the vault took it", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, "anthropic", "anthropic", VAULT)
    const { run } = cli(bundlesRoot, { storeAuthCredentials: async () => undefined, promptSecret: async () => "k", canAskPerson: () => true, runV2Command: vi.fn(async () => null) })
    await expect(run("auth", "--agent", "slugger")).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("the credential is only in the agent's vault") })
  })

  it.each(["--from-vault", "--credential-stdin", "--second"])("refuses %s, which only ouro-v2 takes, for an agent on v1", async (flag) => {
    const { deps, run } = cli(home({ butler: "v1", slugger: "v2" }))
    await expect(run("auth", "--agent", "butler", "--provider", "github-copilot", flag)).rejects.toMatchObject({ code: "needs-v2", message: expect.stringContaining(`\`ouro auth ${flag}\` works for agents that run on ouro-v2, and butler runs on v1`) })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("signs in to GitHub Copilot and hands the credential to ouro-v2 on its stdin", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const runAuthFlow = vi.fn()
    const { deps, run } = cli(bundlesRoot, {
      runAuthFlow,
      collectAuthCredentials: vi.fn(async ({ onProgress }) => {
        onProgress?.("checking GitHub CLI credentials...")
        return { githubToken: "gho_synthetic", baseUrl: "https://copilot.example.test" }
      }),
    })

    expect(await run("auth", "--agent", "slugger", "--provider", "github-copilot")).toBe("")

    expect(deps.runV2Command.mock.calls).toEqual([stored("github-copilot", bundlesRoot, JSON.stringify({ githubToken: "gho_synthetic", baseUrl: "https://copilot.example.test" }))])
    expect(JSON.stringify(deps.writeStdout.mock.calls)).not.toContain("gho_synthetic")
    expect(runAuthFlow).not.toHaveBeenCalled()
  })

  it("stores nothing when the sign-in fails", async () => {
    const { deps, run } = cli(home({ slugger: "v2" }), { collectAuthCredentials: vi.fn(async () => { throw new Error("no Copilot access") }) })
    await expect(run("auth", "--agent", "slugger", "--provider", "github-copilot")).rejects.toThrow("no Copilot access")
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([
    ["anthropic", "Anthropic API key: "],
    ["openai-codex", "OpenAI API key: "],
    ["minimax", "MiniMax API key: "],
  ])("asks for the %s key unseen, or reads it from a file", async (provider, question) => {
    const bundlesRoot = home({ slugger: "v2" })
    const promptSecret = vi.fn(async () => " typed-key ")
    const { deps, run } = cli(bundlesRoot, { promptSecret, canAskPerson: () => true })
    const keyFile = path.join(path.dirname(bundlesRoot), "key")
    fs.writeFileSync(keyFile, "filed-key\n")

    await run("auth", "--agent", "slugger", "--provider", provider)
    await run("auth", "--agent", "slugger", "--provider", provider, "--api-key-file", keyFile)

    expect(promptSecret.mock.calls).toEqual([[question]])
    expect(deps.runV2Command.mock.calls).toEqual([stored(provider, bundlesRoot, "typed-key"), stored(provider, bundlesRoot, "filed-key")])
  })

  it("signs in to the outward lane's provider when none is named", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    setLanes(bundlesRoot, "minimax", "anthropic")
    const { deps, run } = cli(bundlesRoot, { promptSecret: async () => "k", canAskPerson: () => true })
    await run("auth", "--agent", "slugger")
    expect(deps.runV2Command.mock.calls).toEqual([stored("minimax", bundlesRoot, "k")])
  })

  it("refuses what ouro-v2 can't use, names the next command and stores nothing", async () => {
    const bundlesRoot = home({ slugger: "v2", butler: "v1" })
    const promptSecret = vi.fn(async () => "sk-ant-oat01-synthetic")
    const { deps, run } = cli(bundlesRoot, { promptSecret, canAskPerson: () => true })
    const auth = (agent: string, provider: string, ...rest: string[]) => run("auth", "--agent", agent, "--provider", provider, ...rest)

    await expect(auth("slugger", "azure")).rejects.toMatchObject({ code: "provider-not-on-v2" })
    await expect(auth("slugger", "anthropic", "--api-key-file", "/k", "--base-url", "https://gateway.test")).rejects.toMatchObject({
      code: "v1-only-flag", message: expect.stringMatching(/run: ouro auth --agent slugger --provider anthropic --api-key-file \/k$/),
    })
    await expect(auth("slugger", "anthropic")).rejects.toMatchObject({ code: "usage", message: expect.stringContaining("uses an API key") })
    promptSecret.mockResolvedValue(" ")
    await expect(auth("slugger", "anthropic")).rejects.toThrow("No key was typed")
    await expect(auth("slugger", "github-copilot", "--api-key-file", "/k")).rejects.toMatchObject({ code: "usage", message: expect.stringMatching(/--provider github-copilot$/) })
    await expect(auth("butler", "minimax", "--api-key-file", "/k")).rejects.toMatchObject({ code: "usage", message: expect.stringMatching(/run: ouro auth --agent butler --provider minimax$/) })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([
    ["no terminal", { promptSecret: async () => "k", canAskPerson: () => false }],
    ["no way to hide what is typed", { canAskPerson: () => true }],
  ])("says how to give the key with %s", async (_where, over) => {
    const { run } = cli(home({ slugger: "v2" }), over)
    await expect(run("auth", "--agent", "slugger", "--provider", "anthropic")).rejects.toMatchObject({
      code: "needs-terminal", message: expect.stringContaining("run: ouro auth --agent slugger --provider anthropic --api-key-file <path, or /dev/stdin>"),
    })
  })

  it("never says it is signed in when ouro-v2 is missing or refuses", async () => {
    const over = { promptSecret: async () => "k", canAskPerson: () => true }
    const missing = cli(home({ slugger: "v2" }), { ...over, runV2Command: vi.fn(async () => null) })
    await expect(missing.run("auth", "--agent", "slugger", "--provider", "anthropic")).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("the credential wasn't saved") })
    const refused = cli(home({ slugger: "v2" }), { ...over, runV2Command: vi.fn(async () => 1) })
    expect(await refused.run("auth", "--agent", "slugger", "--provider", "anthropic")).toBe("")
    expect(refused.deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("offers only the providers ouro-v2 has under connect", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)
    const said = await run("connect", "providers", "--agent", "slugger")
    expect(said).toContain("--provider github-copilot")
    expect(said).not.toContain("--provider azure")
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("refreshes each lane and active fallback provider once, only with a vault", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)

    expect(await run("provider", "refresh", "--agent", "slugger")).toBe([
      "Nothing to refresh: slugger has no vault configured in agent.json.",
      "To replace it, run: ouro auth --agent slugger --provider anthropic",
    ].join("\n"))
    expect(deps.runV2Command).not.toHaveBeenCalled()

    // `ouro` signs in to none of these, so ouro-v2 takes the credential.
    setLanes(bundlesRoot, "openai", "openai", {})
    expect(await run("provider", "refresh", "--agent", "slugger")).toContain("run: ouro auth --agent slugger --provider openai --credential-stdin")

    setLanes(bundlesRoot, "anthropic", "github-copilot", VAULT)
    expect(await run("provider", "refresh", "--agent", "slugger")).toBe("")
    expect(deps.runV2Command.mock.calls).toEqual([refreshed(bundlesRoot, "anthropic"), refreshed(bundlesRoot, "github-copilot")])
    expect(deps.sendCommand).not.toHaveBeenCalled()

    deps.runV2Command.mockClear()
    const inner = [{ provider: "minimax", model: "m" }, { provider: "anthropic", model: "n" }]
    setLanes(bundlesRoot, "anthropic", "anthropic", { ...VAULT, providerFallback: { inner, chains: { outward: [{ provider: "openai-codex", model: "o" }] } } })
    await run("provider", "refresh", "--agent", "slugger")
    expect(deps.runV2Command.mock.calls).toEqual(["anthropic", "openai-codex", "minimax"].map(p => refreshed(bundlesRoot, p)))

    deps.runV2Command.mockClear()
    setLanes(bundlesRoot, "anthropic", "anthropic", { ...VAULT, providerFallback: { enabled: false, inner } })
    await run("provider", "refresh", "--agent", "slugger")
    expect(deps.runV2Command.mock.calls).toEqual([refreshed(bundlesRoot, "anthropic")])
  })

  it("refreshes nothing for a synthetic lane, a missing inner lane or a fallback entry without a model", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)
    const inner = [{ provider: "minimax" }, { provider: "minimax", model: " " }, "minimax", { provider: "openai-codex", model: "o" }]
    setLanes(bundlesRoot, "synthetic", "anthropic", { ...VAULT, inner: undefined, providerFallback: { inner } })
    expect(await run("provider", "refresh", "--agent", "slugger")).toBe("")
    expect(deps.runV2Command.mock.calls).toEqual([refreshed(bundlesRoot, "openai-codex")])
  })

  it("refreshes engine-only names without offering them for interactive sign-in", async () => {
    const bundlesRoot = home({ slugger: "v2" })
    const { deps, run } = cli(bundlesRoot)
    const refresh = () => run("provider", "refresh", "--agent", "slugger")
    setLanes(bundlesRoot, "openai", "copilot", { ...VAULT, providerFallback: { inner: [{ provider: "openai-compat", model: "m" }] } })
    await refresh()
    expect(deps.runV2Command.mock.calls).toEqual(["openai", "copilot", "openai-compat"].map(p => refreshed(bundlesRoot, p)))
    deps.runV2Command.mockClear()
    setLanes(bundlesRoot, "anthropic", "unsupported", VAULT)
    await expect(refresh()).rejects.toMatchObject({ code: "provider-not-on-v2" })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })
})
