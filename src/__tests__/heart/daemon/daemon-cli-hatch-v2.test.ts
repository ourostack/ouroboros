// `ouro hatch` where agents run on ouro-v2: the bundle it writes, who keeps the credential, and what starts the agent.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

vi.mock("../../../heart/machine-identity", async (original) => ({ ...await original<object>(), loadOrCreateMachineIdentity: vi.fn() }))

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { runHatchFlow } from "../../../heart/hatch/hatch-flow"

let home = ""
let bundlesRoot = ""

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-hatch-"))
  bundlesRoot = path.join(home, "AgentBundles")
  fs.mkdirSync(bundlesRoot)
})
afterEach(() => fs.rmSync(home, { recursive: true, force: true }))

function agentHere(name: string, meta: object): void {
  const root = path.join(bundlesRoot, `${name}.ouro`)
  fs.mkdirSync(root)
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, sync: { enabled: true, remote: "origin" }, vault: { email: "a@example.com" }, humanFacing: { provider: "minimax", model: "m" }, agentFacing: { provider: "minimax", model: "m" } }))
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify(meta))
}

function answersFile(answers: object): string {
  const file = path.join(home, "hatch.json")
  fs.writeFileSync(file, JSON.stringify(answers))
  return file
}

const ANSWERS = { agentName: "Ada", humanName: "Sam", provider: "anthropic", credentials: { apiKey: "sk-ant-api-1" } }

function run(args: string[], over: Partial<OuroCliDeps> = {}) {
  const out: string[] = []
  const setExitCode = vi.fn()
  const createVault = vi.fn(async () => undefined)
  const deps = {
    socketPath: path.join(home, "none.sock"),
    homeDir: home,
    platform: "darwin",
    bundlesRoot,
    writeStdout: (text: string) => { out.push(text) },
    setExitCode,
    checkSocketAlive: async () => false,
    sendCommand: vi.fn(),
    startDaemonProcess: vi.fn(),
    findOuroV2: () => "/bin/ouro-v2",
    runV2Command: vi.fn(async () => 0),
    captureV2Command: vi.fn(async () => ({ exitCode: 0, stdout: "Ada: running", stderr: "" })),
    startV2Chat: vi.fn(async () => 0),
    startChat: vi.fn(),
    canAskPerson: () => false,
    runHatchFlow: (input: Parameters<typeof runHatchFlow>[0]) => runHatchFlow(input, { bundlesRoot, createVault }),
    ...over,
  } as unknown as OuroCliDeps
  return { done: runOuroCli(args, deps), deps, out, setExitCode, createVault, root: path.join(bundlesRoot, "Ada.ouro") }
}

/** `run`, for a describe that gives its own. */
const make = run

const read = (root: string, file: string) => JSON.parse(fs.readFileSync(path.join(root, file), "utf-8"))

describe("ouro hatch on a machine whose agents run on ouro-v2", () => {
  it("makes a bundle ouro-v2 runs, hands it the key, starts it there and leaves v1's daemon alone", async () => {
    const { done, deps, out, setExitCode, root } = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"])
    await done
    const agent = read(root, "agent.json")
    expect(agent).toMatchObject({ enabled: true, outward: { provider: "anthropic" }, inner: { provider: "anthropic" } })
    for (const key of ["humanFacing", "agentFacing", "provider", "vault"]) expect(agent).not.toHaveProperty(key)
    expect(read(root, "bundle-meta.json")).toMatchObject({ engine: "rust-v2", bundleSchemaVersion: expect.any(Number) })
    expect(fs.readFileSync(path.join(root, ".gitignore"), "utf-8")).toBe("state/\ndesk/.state/\n")
    const backup = read(root, "state/first-backup.json")
    expect(backup.name).toMatch(/^ouro-[a-f0-9-]+$/)
    expect(Object.keys(backup.files)).toEqual(expect.arrayContaining(["agent.json", ".gitignore", "bundle-meta.json"]))
    expect(Object.keys(backup.files)).not.toContainEqual(expect.stringMatching(/^state\//))
    expect(JSON.parse(Buffer.from(backup.files["agent.json"], "base64").toString())).toEqual(agent)
    expect(deps.runV2Command).toHaveBeenCalledWith("auth", ["auth", "--provider", "anthropic", "--credential-stdin", "--bundle", root], { input: "sk-ant-api-1" })
    expect(deps.captureV2Command).toHaveBeenCalledWith(["up", "--bundle", root])
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(out.join("\n")).toContain("Talk to it: ouro chat Ada")
    expect(out.join("\n")).toContain("ouro vault create --agent Ada")
    expect(out.join("\n")).not.toContain("sk-ant-api-1")
    expect(setExitCode).not.toHaveBeenCalled()
  })

  it("asks for what flags leave out, hides the key, and opens the chat", async () => {
    agentHere("bob", { engine: "rust-v2" })
    const answers: Record<string, string> = { "Hatchling name: ": "Ada", "Your name: ": "" }
    const { done, deps, root } = run(["hatch", "--provider", "openai-codex"], {
      canAskPerson: () => true,
      promptInput: vi.fn(async (question: string) => answers[question]!),
      promptSecret: vi.fn(async () => " sk-1 "),
    })
    await done
    expect(deps.promptSecret).toHaveBeenCalledWith("OpenAI API key: ")
    expect(deps.runV2Command).toHaveBeenCalledWith("auth", expect.arrayContaining(["openai-codex"]), { input: "sk-1" })
    expect(deps.startV2Chat).toHaveBeenCalledWith("Ada", root)
    expect(deps.startChat).not.toHaveBeenCalled()
  })

  it("asks for the provider again until it gets one, by the name the page uses", async () => {
    const answers = ["", "nope", "OpenAI Codex"]
    const promptInput = vi.fn(async () => answers.shift()!)
    const { done, out, root } = run(["hatch", "--agent", "Ada", "--human", "Sam", "--no-chat"], { canAskPerson: () => true, promptInput, promptSecret: vi.fn(async () => "sk-made-up") })
    await done
    expect(promptInput).toHaveBeenCalledTimes(3)
    expect(out.join("\n")).toContain('"nope" isn\'t one of these')
    expect(read(root, "agent.json")).toMatchObject({ outward: { provider: "openai-codex" } })
  })

  it.each([
    ["the name", ["hatch"], ["q"], []],
    ["the provider", ["hatch", "--agent", "Ada", "--human", "Sam"], ["q"], []],
    ["the key", ["hatch", "--agent", "Ada", "--human", "Sam", "--provider", "anthropic"], [], ["", "q"]],
  ])("makes nothing when the person leaves at %s", async (_where, args, typed, secrets) => {
    const { done, root } = run(args, { canAskPerson: () => true, promptInput: vi.fn(async () => typed.shift()!), promptSecret: vi.fn(async () => secrets.shift()!) })
    await expect(done).rejects.toThrow("No agent was made. Nothing was changed.")
    expect(fs.existsSync(root)).toBe(false)
  })

  it("asks again for a name or a key it can't use", async () => {
    agentHere("bob", { engine: "rust-v2" })
    const typed = ["", "no/slashes", "bob", "Ada"]
    const secrets = ["", "sk-ant-oat01-made-up", "sk-ant-api-1"]
    const { done, deps, out } = run(["hatch", "--human", "Sam", "--provider", "anthropic", "--no-chat"], { canAskPerson: () => true, promptInput: vi.fn(async () => typed.shift()!), promptSecret: vi.fn(async () => secrets.shift()!) })
    await done
    expect(out.join("\n")).toContain("There is already an agent in")
    expect(out.join("\n")).toContain("No key was typed. Try again")
    expect(out.join("\n")).toContain("Claude sign-in token")
    expect(deps.runV2Command).toHaveBeenCalledWith("auth", expect.anything(), { input: "sk-ant-api-1" })
  })

  it.skipIf(process.platform === "win32")("gives commands this terminal can run when ouro isn't on its PATH yet", async () => {
    fs.mkdirSync(path.join(home, ".ouro-cli", "bin"), { recursive: true })
    fs.writeFileSync(path.join(home, ".ouro-cli", "bin", "ouro"), "")
    vi.stubEnv("PATH", "")
    try {
      const bare = /(^|[ `])ouro (chat|connect|vault|auth|up|doctor|hatch)/m
      const fine = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"])
      await fine.done
      expect(fine.out.join("\n")).toContain("Talk to it: ~/.ouro-cli/bin/ouro chat Ada")
      expect(fine.out.join("\n")).not.toMatch(bare)

      const failing = run(["hatch", "--answers", answersFile({ ...ANSWERS, agentName: "Bo" }), "--no-chat"], { captureV2Command: async () => ({ exitCode: 1, stdout: "", stderr: "it didn't start. Run: ouro-v2 doctor --agent Bo" }) })
      await failing.done
      expect(failing.out.join("\n")).toContain("~/.ouro-cli/bin/ouro doctor --agent Bo")
      expect(failing.out.join("\n")).not.toMatch(bare)

      const wrong = run(["hatch", "--answers", answersFile({ ...ANSWERS, agentName: "" })])
      await expect(wrong.done).rejects.toThrow("~/.ouro-cli/bin/ouro hatch --answers")
    } finally {
      vi.unstubAllEnvs()
    }
  })

  it("waits for the first up to report on the copy before opening chat", async () => {
    const order: string[] = []
    const { done } = run(["hatch", "--answers", answersFile(ANSWERS)], {
      canAskPerson: () => true,
      captureV2Command: async ([verb, , root]) => {
        expect(verb).toBe("up")
        expect(read(root!, "state/first-backup.json").files["agent.json"]).toBeTruthy()
        return { exitCode: 0, stdout: "Private backup of the initial files", stderr: "" }
      },
      writeStdout: (text) => { if (text.includes("Private backup")) order.push("reported") },
      startV2Chat: async () => { order.push("chat"); return 0 },
    })
    await done
    expect(order).toEqual(["reported", "chat"])
  })

  it("makes a vault when given its unlock secret, before any file is written", async () => {
    const secret = path.join(home, "secret")
    fs.writeFileSync(secret, "Correct-horse-9\n")
    const args = ["hatch", "--answers", answersFile(ANSWERS), "--secret-file", secret, "--no-chat"]
    const failed = run(args, { runHatchFlow: (input) => runHatchFlow(input, { bundlesRoot, createVault: async () => { throw new Error("the vault server is down") } }) })
    await expect(failed.done).rejects.toThrow("the vault server is down")
    expect(fs.existsSync(failed.root)).toBe(false)

    const storeAuthCredentials = vi.fn(async () => undefined)
    const { done, createVault, root, out } = run(args, { storeAuthCredentials })
    await done
    expect(createVault).toHaveBeenCalledWith("Ada", "Correct-horse-9")
    expect(read(root, "agent.json").vault.email).toContain("@")
    expect(storeAuthCredentials).toHaveBeenCalledWith("Ada", "anthropic", { apiKey: "sk-ant-api-1" })
    expect(out.join("\n")).not.toContain("ouro vault create")
  })

  it("finishes the agent and says how to open its vault when this machine can't keep what opens it", async () => {
    const secret = path.join(home, "secret")
    fs.writeFileSync(secret, "Correct-horse-9\n")
    const { done, root, out, setExitCode } = run(["hatch", "--answers", answersFile(ANSWERS), "--secret-file", secret, "--no-chat"], {
      runHatchFlow: (input) => runHatchFlow(input, { bundlesRoot, createVault: async () => new Error("the keychain is locked") }),
      storeAuthCredentials: async () => { throw new Error("the vault is locked") },
    })
    await done
    expect(read(root, "agent.json")).toMatchObject({ enabled: true, vault: { email: expect.stringContaining("@") } })
    expect(out.join("\n")).toContain("the keychain is locked\nOnce that is fixed: ouro vault unlock --agent Ada")
    expect(out.join("\n")).toContain("ouro auth --agent Ada --provider anthropic")
    expect(setExitCode).toHaveBeenCalledWith(1)
  })

  it("still stops a v1 hatch when the vault's unlock material isn't kept", async () => {
    await expect(runHatchFlow({ agentName: "Ada", humanName: "Sam", provider: "anthropic", credentials: { setupToken: "t" }, vaultUnlockSecret: "s" }, { bundlesRoot, createVault: async () => new Error("the keychain is locked") })).rejects.toThrow("the keychain is locked")
  })

  it("finds the Copilot address for a GitHub token", async () => {
    const { done, deps } = run(["hatch", "--answers", answersFile({ ...ANSWERS, provider: "github-copilot", credentials: { githubToken: "gho_1" } }), "--no-chat"], { discoverCopilotBaseUrl: async () => "https://api.example.com" })
    await done
    expect(deps.runV2Command).toHaveBeenCalledWith("auth", expect.any(Array), { input: JSON.stringify({ githubToken: "gho_1", baseUrl: "https://api.example.com" }) })
  })

  it.each([
    ["a missing name", { ...ANSWERS, agentName: "" }, "usage", "needs a name"],
    ["a name that is a path", { ...ANSWERS, agentName: "../Ada" }, "usage", "can't be an agent's name"],
    ["a missing provider", { ...ANSWERS, provider: undefined }, "usage", "needs a provider"],
    ["a provider only v1 has", { ...ANSWERS, provider: "azure" }, "provider-not-on-v2", "has no azure provider"],
    ["no credentials", { ...ANSWERS, credentials: undefined }, "usage", 'Add "credentials": {"apiKey": "..."}'],
    ["no Copilot credentials", { ...ANSWERS, provider: "github-copilot", credentials: undefined }, "usage", 'Add "credentials": {"githubToken": "..."}'],
    ["a Copilot address without its token", { ...ANSWERS, provider: "github-copilot", credentials: { baseUrl: "https://api.example.com" } }, "usage", "uses githubToken (--github-token) for github-copilot. Nothing was changed"],
    ["a Claude sign-in token as a setup token", { ...ANSWERS, credentials: { setupToken: "sk-ant-oat01" } }, "usage", "can't use setupToken (--setup-token)"],
    ["a blank key", { ...ANSWERS, credentials: { apiKey: "  " } }, "usage", "which uses apiKey"],
    ["a Claude sign-in token as a key", { ...ANSWERS, credentials: { apiKey: "sk-ant-oat01" } }, "usage", "works only for agents on v1"],
    ["a v1 OpenAI sign-in", { ...ANSWERS, provider: "openai-codex", credentials: { oauthAccessToken: "t" } }, "usage", '"provider": "openai-codex", "credentials": {"apiKey"'],
  ])("refuses %s and writes nothing", async (_what, answers, code, says) => {
    const { done, deps } = run(["hatch", "--answers", answersFile(answers), "--no-chat"])
    await expect(done).rejects.toMatchObject({ code, message: expect.stringContaining(says) })
    expect(fs.readdirSync(bundlesRoot)).toEqual([])
    await expect(run(["hatch", "--answers", answersFile(ANSWERS)], { findOuroV2: () => null, installOuroV2: async () => { throw new Error("disk full") } }).done).rejects.toThrow("so no agent was made: disk full.\nTry again")
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("leaves an agent of that name as it was", async () => {
    agentHere("Ada", { engine: "rust-v2" })
    const before = read(path.join(bundlesRoot, "Ada.ouro"), "agent.json")
    const { done, root } = run(["hatch", "--answers", answersFile(ANSWERS)])
    await expect(done).rejects.toMatchObject({ code: "bundle-exists", message: expect.stringContaining("ouro up --agent Ada") })
    expect(read(root, "agent.json")).toEqual(before)
  })

  it("says how to give a key when there is no terminal to type it in", async () => {
    const { done } = run(["hatch", "--agent", "Ada", "--provider", "minimax"])
    await expect(done).rejects.toMatchObject({ code: "needs-terminal", message: expect.stringContaining("ouro hatch --answers <path>") })
    expect(fs.readdirSync(bundlesRoot)).toEqual([])
  })

  it.each([
    ["refuses the credential", { runV2Command: async () => 4 }, 4],
    ["has gone", { runV2Command: async () => null }, 1],
  ])("keeps the new agent, unstarted, when ouro-v2 %s", async (_how, over, code) => {
    const { done, deps, out, setExitCode, root } = run(["hatch", "--answers", answersFile(ANSWERS)], over as Partial<OuroCliDeps>)
    await done
    expect(fs.existsSync(root)).toBe(true)
    expect(out.join("\n")).toContain("ouro auth --agent Ada --provider anthropic, then ouro up --agent Ada")
    expect(setExitCode).toHaveBeenCalledWith(code)
    expect(deps.captureV2Command).not.toHaveBeenCalled()
  })

  const REFUSED = { exitCode: 4, stdout: "", stderr: JSON.stringify({ error: { code: "credential_error", problem: "this machine can't keep a credential: no keyring" } }) }

  it("makes no agent on Linux when ouro-v2 can't keep its key, and says why", async () => {
    const { done, deps } = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"], { platform: "linux", captureV2Command: vi.fn(async () => REFUSED) })
    await expect(done).rejects.toMatchObject({ code: "key-not-kept", message: expect.stringMatching(/no keyring\. Nothing was changed\..*ouro hatch/) })
    expect(deps.captureV2Command).toHaveBeenCalledWith(["auth", "--provider", "anthropic", "--can-keep", "--json"])
    expect(fs.readdirSync(bundlesRoot)).toEqual([])
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([
    ["it can", { exitCode: 0, stdout: "{}", stderr: "" }],
    ["it is too old to say", { exitCode: 2, stdout: "", stderr: "auth does not accept --can-keep" }],
    ["it says nothing", { exitCode: 0, stdout: "", stderr: "" }],
  ])("hatches on Linux when ouro-v2 is asked and %s", async (_what, answer) => {
    const { done, root } = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"], { platform: "linux", captureV2Command: async () => answer })
    await done
    expect(fs.existsSync(root)).toBe(true)
  })

  it("hatches on the machine it runs on when no platform is named", async () => {
    const { done, root } = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"], { platform: undefined })
    await done
    expect(fs.existsSync(root)).toBe(true)
  })

  it.each([
    ["github-copilot", { githubToken: "gho_1", baseUrl: "b" }],
    ["anthropic", ANSWERS.credentials],
  ])("doesn't ask whether ouro-v2 can keep a %s key that its new vault can give", async (provider, credentials) => {
    const secret = path.join(home, "secret")
    fs.writeFileSync(secret, "Correct-horse-9\n")
    const { done, deps } = run(["hatch", "--answers", answersFile({ ...ANSWERS, provider, credentials }), "--secret-file", secret, "--no-chat"], { platform: "linux", storeAuthCredentials: async () => undefined })
    await done
    expect(deps.captureV2Command).not.toHaveBeenCalledWith(expect.arrayContaining(["--can-keep"]))
  })

  it("points at doctor when the new agent doesn't start", async () => {
    const { done, deps, out, setExitCode } = run(["hatch", "--answers", answersFile(ANSWERS)], { canAskPerson: () => true, captureV2Command: async () => ({ exitCode: 1, stdout: "", stderr: "no" }) })
    await done
    expect(out.join("\n")).toContain("ouro doctor --agent Ada")
    expect(setExitCode).toHaveBeenCalledWith(1)
    expect(deps.startV2Chat).not.toHaveBeenCalled()
  })
})

describe("ouro hatch with a file of answers only ouro-v2 understands", () => {
  const FULL = { ...ANSWERS, helpWith: "school emails", manner: "short", computer: "sams-mac", talk: { on: "telegram", token: "t-1", id: "5" } }

  const HELP = { exitCode: 0, stdout: '{"commands":[{"name":"hatch"}]}', stderr: "" }
  const run = (args: string[], over: Partial<OuroCliDeps> = {}) => make(args, { captureV2Command: vi.fn(async () => HELP), installOuroCommand: vi.fn(), ...over })

  it("hands ouro-v2 the whole file, and leaves the rest to it", async () => {
    const file = answersFile(FULL)
    const { done, deps, setExitCode, out } = run(["hatch", "--answers", file], { canAskPerson: () => true })
    expect(await done).toBe("")
    expect((deps.runV2Command as ReturnType<typeof vi.fn>).mock.calls).toEqual([["hatch", ["hatch", "--answers", file], { aboutAgent: "Ada" }]])
    // ouro-v2 also ends well when it made no agent, such as with no account for a model.
    expect(deps.installOuroCommand).not.toHaveBeenCalled()
    expect(deps.startV2Chat).not.toHaveBeenCalled()
    expect(fs.readdirSync(bundlesRoot)).toEqual([])
    expect(setExitCode).not.toHaveBeenCalled()
    expect(out.join("\n")).not.toContain("sk-ant-api-1")
  })

  it.each(["helpWith", "manner", "computer", "model", "talk"])("does so for %s alone, even beside an agent on v1", async (key) => {
    agentHere("bob", {})
    const { done, deps } = run(["hatch", "--answers", answersFile({ humanName: "Sam", [key]: "x" }), "--no-chat"])
    await done
    expect(deps.runV2Command).toHaveBeenCalledWith("hatch", expect.anything(), { aboutAgent: "" })
  })

  it("passes on how ouro-v2 ended", async () => {
    const { done, setExitCode } = run(["hatch", "--answers", answersFile(FULL)], { runV2Command: async () => 2 })
    await done
    expect(setExitCode).toHaveBeenCalledWith(2)
  })

  it("says to update an ouro-v2 from before it could hatch, and doesn't run it", async () => {
    const { done, deps } = run(["hatch", "--answers", answersFile(FULL)], { captureV2Command: async () => ({ exitCode: 0, stdout: '{"commands":[{"name":"up"}]}', stderr: "" }) })
    await expect(done).rejects.toMatchObject({ code: "v2-too-old", message: expect.stringContaining("Nothing was changed. Run ouro update, then run this again.") })
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([["the four older answers", ANSWERS], ["all of them", FULL]])("refuses an answer nobody knows beside %s, before anything is made", async (_which, answers) => {
    const { done, deps } = run(["hatch", "--answers", answersFile({ ...answers, helpwith: "x", telegram: {} })])
    await expect(done).rejects.toMatchObject({ code: "usage", message: expect.stringMatching(/"helpwith", "telegram" in .* aren't answers.*Nothing was changed.*helpWith/) })
    const one = run(["hatch", "--answers", answersFile({ ...answers, helpwith: "x" })])
    await expect(one.done).rejects.toThrow("isn't an answer")
    expect(deps.runV2Command).not.toHaveBeenCalled()
    expect(fs.readdirSync(bundlesRoot)).toEqual([])
  })

  it.each([["missing", { captureV2Command: async () => null }], ["gone since", { runV2Command: async () => null }]])("says what to install where ouro-v2 is %s", async (_how, over) => {
    const { done } = run(["hatch", "--answers", answersFile(FULL)], over)
    await expect(done).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("no agent was made. Nothing was changed.") })
    expect(fs.readdirSync(bundlesRoot)).toEqual([])
  })

  it("refuses flags that would be dropped, and says where each goes", async () => {
    const file = answersFile(FULL)
    const named = run(["hatch", "--answers", file, "--agent", "Bo", "--human", "Al", "--provider", "minimax", "--api-key", "sk-9"])
    await expect(named.done).rejects.toMatchObject({ code: "usage", message: expect.stringContaining("so --agent, --human, --provider, a credential can't go beside it. Nothing was changed.") })
    const vault = run(["hatch", "--answers", file, "--secret-file", "s", "--migration-path", "m"])
    await expect(vault.done).rejects.toMatchObject({ code: "usage", message: expect.stringMatching(/--secret-file, --migration-path can't.*ouro vault create --agent <name> --secret-file <path>/) })
    for (const { deps } of [named, vault]) expect(deps.runV2Command).not.toHaveBeenCalled()
    await expect(named.done).rejects.toThrow(expect.not.stringContaining("sk-9"))
  })

  it.each([
    [{ provider: "openai-codex", credentials: { oauthAccessToken: "s-1" } }, '"oauthAccessToken"', "Give apiKey for openai-codex"],
    [{ credentials: { apiKey: "s-1", setupToken: "s-2" } }, '"setupToken"', "Give apiKey for anthropic"],
    [{ provider: "github-copilot", credentials: { apiKey: "s-1", githubToken: "s-2", baseUrl: "https://example.com" } }, '"apiKey"', "Give githubToken for github-copilot"],
  ])("names a credential ouro-v2 would leave out: %j", async (over, named, fix) => {
    const { done, deps } = run(["hatch", "--answers", answersFile({ ...FULL, ...over })])
    const error = await done.catch((e: Error) => e) as Error
    expect(error).toMatchObject({ code: "usage", message: expect.stringContaining(`can't use ${named} in the credentials`) })
    expect(error.message).toContain(fix)
    expect(error.message).not.toMatch(/s-[12]/)
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it.each([
    ["GitHub Copilot's two fields", { provider: "github-copilot ", credentials: { githubToken: "g", baseUrl: "https://example.com" } }],
    ["no credentials", { credentials: undefined }],
    ["no provider", { provider: undefined, credentials: { githubToken: "g" } }],
    ["a provider only it can refuse", { provider: "azure", credentials: { apiKey: "k", endpoint: "e" } }],
  ])("leaves %s to ouro-v2", async (_what, over) => {
    const { done, deps } = run(["hatch", "--answers", answersFile({ ...FULL, ...over })])
    await done
    expect(deps.runV2Command).toHaveBeenCalledTimes(1)
  })

  it.skipIf(process.platform === "win32")("asks for an ordinary file where ouro-v2 couldn't open what it was given", async () => {
    const fd = fs.openSync(answersFile(FULL), "r")
    try {
      const { done, deps } = run(["hatch", "--answers", `/dev/fd/${fd}`])
      await expect(done).rejects.toMatchObject({ code: "usage", message: expect.stringContaining("Save them in a file only you can read, run ouro hatch --answers <path>") })
      expect(deps.runV2Command).not.toHaveBeenCalled()
    } finally {
      fs.closeSync(fd)
    }
  })

  it("reads a file Windows PowerShell saved", async () => {
    const file = path.join(home, "hatch.json")
    fs.writeFileSync(file, Buffer.from(`\ufeff${JSON.stringify(FULL)}\r\n`, "utf16le"))
    const { done, deps } = run(["hatch", "--answers", file])
    await done
    expect(deps.runV2Command).toHaveBeenCalledWith("hatch", ["hatch", "--answers", file], { aboutAgent: "Ada" })
  })
})

describe("which engine a new agent gets", () => {
  const onV1 = async (over: Partial<OuroCliDeps>) => {
    const hatched = vi.fn(async () => { throw new Error("stop here") })
    const { done } = run(["hatch", "--answers", answersFile({ ...ANSWERS, credentials: { setupToken: "t" } })], { ...over, runHatchFlow: hatched as unknown as OuroCliDeps["runHatchFlow"] })
    await expect(done).rejects.toThrow("stop here")
    expect((hatched.mock.calls as unknown[][])[0]![0]).not.toHaveProperty("engine")
  }

  it("is v1 where ouro-v2 isn't installed", () => onV1({ findOuroV2: () => null }))

  it("is ouro-v2 on a new computer, which `ouro` installs first", async () => {
    let installed = false
    const installOuroV2 = vi.fn(async () => { installed = true })
    const { done, root, out } = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"], { findOuroV2: () => installed ? "/bin/ouro-v2" : null, installOuroV2 })
    await done
    expect(installOuroV2).toHaveBeenCalledOnce()
    expect(out.join("\n")).toContain("Installing what runs agents here")
    expect(read(root, "bundle-meta.json")).toMatchObject({ engine: "rust-v2" })
  })

  it("makes no agent when ouro-v2 can't be installed, and says why", async () => {
    const { done } = run(["hatch", "--answers", answersFile(ANSWERS)], { findOuroV2: () => null, installOuroV2: async () => { throw Object.assign(new Error("fetch failed"), { cause: new Error("connect ECONNREFUSED") }) } })
    await expect(done).rejects.toMatchObject({ code: "v2-missing", message: expect.stringMatching(/so no agent was made: fetch failed \(connect ECONNREFUSED\)\.\nTry again, or .*#install-a-release/) })
    expect(fs.readdirSync(bundlesRoot)).toEqual([])
  })

  it("installs ouro-v2 for a file with answers only it understands", async () => {
    let installed = false
    const captureV2Command = vi.fn(async () => installed ? { exitCode: 0, stdout: '"hatch"', stderr: "" } : null)
    const { done, deps } = run(["hatch", "--answers", answersFile({ ...ANSWERS, helpWith: "travel" })], { captureV2Command, installOuroV2: async () => { installed = true } })
    await done
    expect(deps.runV2Command).toHaveBeenCalledWith("hatch", expect.anything(), { aboutAgent: "Ada" })
  })

  it("installs nothing until the answers are good, and nothing for a provider only v1 has", async () => {
    const installOuroV2 = vi.fn()
    const over = { findOuroV2: () => null, installOuroV2 }
    await expect(run(["hatch", "--answers", answersFile({ ...ANSWERS, agentName: "../Ada" })], over).done).rejects.toThrow("Nothing was changed")
    const runHatchFlow = vi.fn(async () => { throw new Error("on v1") }) as unknown as OuroCliDeps["runHatchFlow"]
    await expect(run(["hatch", "--answers", answersFile({ ...ANSWERS, provider: "azure", credentials: { apiKey: "k", endpoint: "https://e", deployment: "d" } })], { ...over, runHatchFlow }).done).rejects.toThrow("on v1")
    expect(installOuroV2).not.toHaveBeenCalled()
  })

  it("stays v1 beside an agent on v1, and installs nothing", async () => {
    agentHere("bob", {})
    const installOuroV2 = vi.fn()
    await onV1({ findOuroV2: () => null, installOuroV2 })
    expect(installOuroV2).not.toHaveBeenCalled()
  })

  it("installs nothing when nobody can answer the guide", async () => {
    const installOuroV2 = vi.fn()
    await expect(run(["hatch"], { runSerpentGuide: vi.fn(), findOuroV2: () => null, installOuroV2 }).done).rejects.toMatchObject({ code: "needs-terminal" })
    expect(installOuroV2).not.toHaveBeenCalled()
  })

  it("is v1 beside an agent on v1", async () => {
    agentHere("bob", {})
    await onV1({})
  })

  it.each([["is off", { enabled: false }], ["has an agent.json that doesn't parse", null]])("is v1 beside only an agent that %s", async (_what, config) => {
    agentHere("bob", {})
    const file = path.join(bundlesRoot, "bob.ouro", "agent.json")
    fs.writeFileSync(file, config ? JSON.stringify({ ...JSON.parse(fs.readFileSync(file, "utf-8")), ...config }) : "{")
    await onV1({})
  })

  it("is v1 on a machine with both", async () => {
    agentHere("bob", {})
    agentHere("cy", { engine: "rust-v2" })
    await onV1({})
  })

  it("is ouro-v2 beside one there and a v1 agent that is off, as `ouro up` starts no v1 daemon for it", async () => {
    agentHere("bob", { engine: "rust-v2" })
    agentHere("cy", {})
    const file = path.join(bundlesRoot, "cy.ouro", "agent.json")
    fs.writeFileSync(file, JSON.stringify({ ...JSON.parse(fs.readFileSync(file, "utf-8")), enabled: false }))
    const { done, deps, root } = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"])
    await done
    expect(read(root, "bundle-meta.json")).toMatchObject({ engine: "rust-v2" })
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
  })

  it("is ouro-v2 on a machine whose only bundle is a library, which is no agent", async () => {
    agentHere("SerpentGuide", {})
    const file = path.join(bundlesRoot, "SerpentGuide.ouro", "agent.json")
    fs.writeFileSync(file, JSON.stringify({ kind: "library" }))
    const { done, root } = run(["hatch", "--answers", answersFile(ANSWERS), "--no-chat"])
    await done
    expect(read(root, "bundle-meta.json")).toMatchObject({ engine: "rust-v2" })
  })

  it("is not decided for v1 when ouro-v2 is only missing", async () => {
    agentHere("bob", { engine: "rust-v2" })
    const { done } = run(["hatch", "--answers", answersFile(ANSWERS)], { findOuroV2: () => null })
    await expect(done).rejects.toMatchObject({ code: "v2-missing", message: expect.stringContaining("Nothing was changed") })
  })
})

describe("hatching with the guide on ouro-v2", () => {
  const guide = (keep: boolean) => vi.fn(async (forV2?: { keep: (agent: string, provider: "github-copilot", credentials: object) => Promise<void> }) => {
    if (keep) {
      agentHere("Ada", { engine: "rust-v2" })
      await forV2!.keep("Ada", "github-copilot", { githubToken: "gho_1", baseUrl: "b" })
      return "Ada"
    }
    return null
  }) as unknown as OuroCliDeps["runSerpentGuide"]

  it("uses the credential the guide saved in the new vault, then starts the agent and its chat there", async () => {
    const storeAuthCredentials = vi.fn()
    const { done, deps, root } = run(["hatch"], { canAskPerson: () => true, runSerpentGuide: guide(true), storeAuthCredentials })
    await done
    expect(storeAuthCredentials).not.toHaveBeenCalled()
    expect(deps.runV2Command).toHaveBeenCalledWith("auth", ["auth", "--provider", "github-copilot", "--from-vault", "--bundle", root])
    expect(deps.captureV2Command).toHaveBeenCalledWith(["up", "--bundle", root])
    expect(deps.startV2Chat).toHaveBeenCalledWith("Ada", root)
    expect(deps.startDaemonProcess).not.toHaveBeenCalled()
  })

  const guideWithKey = () => vi.fn(async (forV2?: { keep: (agent: string, provider: "openai-codex", credentials: object) => Promise<void> }) => {
    agentHere("Ada", { engine: "rust-v2" })
    await forV2!.keep("Ada", "openai-codex", { apiKey: "sk-made-up" })
    return "Ada"
  }) as unknown as OuroCliDeps["runSerpentGuide"]

  it("has ouro-v2 take the guide's OpenAI API key from the new vault, over any older copy", async () => {
    const storeAuthCredentials = vi.fn()
    const { done, deps, root } = run(["hatch"], { canAskPerson: () => true, runSerpentGuide: guideWithKey(), storeAuthCredentials })
    await done
    expect(storeAuthCredentials).not.toHaveBeenCalled()
    expect(deps.runV2Command).toHaveBeenCalledTimes(1)
    expect(deps.runV2Command).toHaveBeenCalledWith("auth", ["auth", "--provider", "openai-codex", "--from-vault", "--replace", "--bundle", root])
    expect(deps.startV2Chat).toHaveBeenCalledWith("Ada", root)
  })

  it("gives ouro-v2 the guide's OpenAI API key directly when it can't use the vault's copy, and never prints it", async () => {
    const runV2Command = vi.fn().mockResolvedValueOnce(1).mockResolvedValue(0)
    const { done, deps, out, setExitCode, root } = run(["hatch"], { canAskPerson: () => true, runSerpentGuide: guideWithKey(), runV2Command })
    await done
    expect(runV2Command).toHaveBeenNthCalledWith(2, "auth", ["auth", "--provider", "openai-codex", "--credential-stdin", "--bundle", root], { input: "sk-made-up" })
    expect(setExitCode).not.toHaveBeenCalled()
    expect(out.join("\n")).not.toContain("sk-made-up")
    expect(deps.startV2Chat).toHaveBeenCalledWith("Ada", root)
  })

  it.each([[["hatch"]], [[]]])("leaves %j without a terminal to v1's guide where ouro-v2 isn't installed", async (args) => {
    const runSerpentGuide = guide(false)
    await run(args, { runSerpentGuide, findOuroV2: () => null, listDiscoveredAgents: () => [] }).done
    expect(runSerpentGuide).toHaveBeenCalledWith()
  })

  it.each(["", "sealed-file"])("doesn't start the guide on Linux when ouro-v2 can't keep a key (unlock store '%s')", async (store) => {
    vi.stubEnv("OURO_VAULT_UNLOCK_STORE", store)
    const runSerpentGuide = guide(true)
    const { done } = run(["hatch"], { platform: "linux", canAskPerson: () => true, runSerpentGuide, captureV2Command: async () => ({ exitCode: 4, stdout: "", stderr: '{"error":{"code":"credential_error","problem":"no keyring"}}' }) })
    await expect(done.finally(() => vi.unstubAllEnvs())).rejects.toMatchObject({ code: "key-not-kept" })
    expect(runSerpentGuide).not.toHaveBeenCalled()
  })

  it("leaves the key question to the guide where the person chose a plaintext vault unlock", async () => {
    vi.stubEnv("OURO_VAULT_UNLOCK_STORE", "plaintext-file")
    const runSerpentGuide = guide(false)
    const { done, deps } = run(["hatch"], { platform: "linux", canAskPerson: () => true, runSerpentGuide })
    await done.finally(() => vi.unstubAllEnvs())
    expect(runSerpentGuide).toHaveBeenCalled()
    expect(deps.captureV2Command).not.toHaveBeenCalled()
  })

  it("starts nothing when the person leaves the guide", async () => {
    const { done, deps } = run(["hatch"], { canAskPerson: () => true, runSerpentGuide: guide(false) })
    expect(await done).toBe("")
    expect(deps.captureV2Command).not.toHaveBeenCalled()
  })

  it.each([[["hatch"], "Hatching an agent asks questions"], [[], "There are no agents here yet"]])("without a terminal, %j says how to answer from a file", async (args, says) => {
    const runSerpentGuide = guide(true)
    const { done } = run(args, { runSerpentGuide, promptInput: vi.fn(), listDiscoveredAgents: () => [] })
    await expect(done).rejects.toMatchObject({ code: "needs-terminal", message: expect.stringContaining(says) })
    expect(runSerpentGuide).not.toHaveBeenCalled()
  })
})
