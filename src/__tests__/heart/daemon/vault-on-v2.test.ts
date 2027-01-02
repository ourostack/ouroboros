// `ouro vault ...` for an agent that runs on ouro-v2: what is handed over, and what `ouro` still does itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { V2_VAULT_COMMANDS } from "../../../heart/daemon/cli-commands/v2"
import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { sayOuro } from "../../../heart/daemon/say-ouro"
import { runV2Command } from "../../../heart/daemon/v2-daemon"

const lane = { provider: "anthropic", model: "m" }
let bundlesRoot: string
const bundle = (agent: string): string => path.join(bundlesRoot, `${agent}.ouro`)

beforeEach(() => {
  bundlesRoot = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "vault-on-v2-")), "AgentBundles")
  for (const agent of ["slugger", "butler"]) {
    fs.mkdirSync(bundle(agent), { recursive: true })
    // No vault, so what `ouro` itself answers needs no server.
    fs.writeFileSync(path.join(bundle(agent), "agent.json"), JSON.stringify({ version: 2, enabled: true, outward: lane, inner: lane }))
  }
  fs.writeFileSync(path.join(bundle("slugger"), "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
})
afterEach(() => fs.rmSync(path.dirname(bundlesRoot), { recursive: true, force: true }))

/** An ouro-v2 whose `help` knows `known`, as the real one answers for one command or for several. */
function cli(known: readonly string[], over: Partial<OuroCliDeps> = {}) {
  const deps = {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot,
    homeDir: path.dirname(bundlesRoot),
    sendCommand: vi.fn(async () => ({ ok: true })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => ""),
    canAskPerson: () => false,
    setExitCode: vi.fn(),
    runV2Command: vi.fn(async (_name: string, _args: string[]): Promise<number | null> => 0),
    captureV2Command: vi.fn(async (args: string[]) => {
      const name = args.slice(1, -1).join(" ")
      return { exitCode: known.length > 0 ? 0 : 2, stdout: JSON.stringify(known.includes(name) ? { name } : { commands: known }), stderr: "" }
    }),
    ...over,
  }
  const run = async (...args: string[]) => {
    const gated = gateCommandArgs(args, false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  return { deps, run }
}

describe("ouro vault for an agent on ouro-v2", () => {
  it.each([
    [["vault", "status"], "vault status", []],
    [["vault", "status", "--store", "sealed-file"], "vault status", ["--store=sealed-file"]],
    [["vault", "config", "status", "--scope", "all"], "vault config status", ["--scope=all"]],
    [["vault", "item", "list"], "vault item list", []],
    [["vault", "item", "list", "--prefix", "-h/"], "vault item list", ["--prefix=-h/"]],
    [["vault", "item", "status", "--item", "travel/hotel"], "vault item status", ["--item=travel/hotel"]],
    [["vault", "item", "get", "--item", "travel/hotel", "--secret-field", "pin"], "vault item get", ["--item=travel/hotel", "--secret-field=pin"]],
    [["vault", "item", "set", "--item", "travel/hotel", "--secret-field", "pin", "--secret-stdin", "--public-field", "city=Oslo", "--public-field", "url=u", "--note", "a = b"], "vault item set", ["--item=travel/hotel", "--secret-field=pin", "--secret-stdin", "--public-field=city=Oslo", "--public-field=url=u", "--note=a = b"]],
    [["vault", "item", "set", "--item", "dns", "--template", "porkbun-api"], "vault item set", ["--item=dns", "--template=porkbun-api"]],
    [["vault", "config", "set", "--key", "voice.path", "--value", "-x"], "vault config set", ["--key=voice.path", "--value=-x"]],
    [["vault", "config", "set", "--key", "voice.token", "--value-file", "/dev/stdin", "--scope", "machine"], "vault config set", ["--key=voice.token", "--scope=machine", "--value-file=/dev/stdin"]],
  ])("hands %j over and prints nothing itself", async (args, name, flags) => {
    const { deps, run } = cli(V2_VAULT_COMMANDS)
    expect(await run(...args, "--agent", "slugger")).toBe("")
    expect(deps.captureV2Command.mock.calls).toEqual([[["help", ...name.split(" "), "--json"]]])
    expect(deps.runV2Command.mock.calls).toEqual([[name, [...name.split(" "), ...flags, "--bundle", bundle("slugger")]]])
    expect(deps.writeStdout).not.toHaveBeenCalled()
    expect(deps.setExitCode).not.toHaveBeenCalled()
  })

  it("pipes a secret setting to ouro-v2 instead of passing it on as an argument", async () => {
    const { deps, run } = cli(V2_VAULT_COMMANDS)
    await run("vault", "config", "set", "--agent", "slugger", "--key", "voice.token", "--value", "synthetic-value")
    expect(deps.runV2Command.mock.calls).toEqual([["vault config set", ["vault", "config", "set", "--key=voice.token", "--value-file=/dev/stdin", "--bundle", bundle("slugger")], { input: "synthetic-value" }]])
  })

  it("keeps a setting the agent's product knows by one bare word, which ouro-v2 doesn't take", async () => {
    const { deps, run } = cli(V2_VAULT_COMMANDS)
    await expect(run("vault", "config", "set", "--agent", "slugger", "--key", "voice", "--value", "x")).rejects.toThrow("credential vault is not configured")
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("passes ouro-v2's exit code on", async () => {
    const { deps, run } = cli(V2_VAULT_COMMANDS, { runV2Command: vi.fn(async () => 1) })
    await run("vault", "item", "list", "--agent", "slugger")
    expect(deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it.each([
    ["is older and has no vault commands", cli.bind(null, [])],
    ["has other vault commands only", cli.bind(null, ["vault item list"])],
    ["isn't here", cli.bind(null, V2_VAULT_COMMANDS, { captureV2Command: async () => null })],
    ["goes away meanwhile", cli.bind(null, V2_VAULT_COMMANDS, { runV2Command: vi.fn(async () => null) })],
    ["answers with something else", cli.bind(null, V2_VAULT_COMMANDS, { captureV2Command: async () => ({ exitCode: 0, stdout: "vault", stderr: "" }) })],
  ])("still answers itself when the ouro-v2 %s", async (_why, start) => {
    const { run } = start()
    expect(await run("vault", "status", "--agent", "slugger")).toContain("vault locator: not configured in agent.json")
  })

  it("never asks ouro-v2 for an agent on v1, nor for the Porkbun commands", async () => {
    const { deps, run } = cli(V2_VAULT_COMMANDS)
    expect(await run("vault", "status", "--agent", "butler")).toContain("agent: butler")
    await expect(run("vault", "ops", "porkbun", "status", "--agent", "slugger", "--account", "a@example.test")).rejects.toThrow("credential vault is not configured")
    await expect(run("vault", "ops", "porkbun", "set", "--agent", "slugger", "--account", "a@example.test")).rejects.toThrow()
    // `ouro` alone has this one.
    await expect(run("vault", "copies-key", "--agent", "slugger")).rejects.toThrow("credential vault is not configured")
    expect(deps.captureV2Command).not.toHaveBeenCalled()
    expect(deps.runV2Command).not.toHaveBeenCalled()
  })

  it("says what ouro-v2 suggests as ouro commands, and leaves a piped value alone", async () => {
    const pipe = "For a supported item, to pipe one value: ouro-v2 vault item get --agent slugger --item 'a | b' | your-command"
    expect(sayOuro(pipe, "slugger")).toBe("For a supported item, to pipe one value: ouro vault item get --item 'a | b' --agent slugger | your-command")
    expect(sayOuro("Fix: run `ouro-v2 vault status --agent slugger`", "slugger")).toBe("Fix: run `ouro vault status --agent slugger`")
    expect(sayOuro("run `ouro-v2 nothing here | cat`", "slugger")).toBe("run `ouro-v2 nothing here | cat`")

    const bin = path.join(path.dirname(bundlesRoot), "bin")
    fs.mkdirSync(bin)
    // Says whether its output is the one this process has, as `vault item get` has to have.
    fs.writeFileSync(path.join(bin, "ouro-v2"), `#!/bin/sh\necho "run \\\`ouro-v2 vault status\\\`" >&2\n[ "$3" = get ] || echo "run \\\`ouro-v2 vault status\\\`"\n`, { mode: 0o755 })
    const out = vi.spyOn(process.stdout, "write").mockReturnValue(true)
    const err = vi.spyOn(process.stderr, "write").mockReturnValue(true)
    try {
      const look = { searchPath: bin, homeDir: path.dirname(bundlesRoot) }
      expect(await runV2Command("vault status", ["vault", "status", "--bundle", bundle("slugger")], look)).toBe(0)
      expect(out.mock.calls.flat().join("")).toContain("vault status --agent slugger`")
      out.mockClear()
      expect(await runV2Command("vault item get", ["vault", "item", "get", "--bundle", bundle("slugger")], look)).toBe(0)
      expect(out).not.toHaveBeenCalled()
      expect(err.mock.calls.flat().join("")).toContain("vault status --agent slugger`")
    } finally {
      out.mockRestore()
      err.mockRestore()
    }
  })
})
