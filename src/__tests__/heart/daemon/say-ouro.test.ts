import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { parseOuroCommand } from "../../../heart/daemon/cli-parse"
import { sayOuro } from "../../../heart/daemon/say-ouro"
import { runV2Command } from "../../../heart/daemon/v2-daemon"

const words = (line: string): string[] => [...line.matchAll(/'([^']*)'|(\S+)/g)].map(([, quoted, bare]) => quoted ?? bare!)

describe("saying ouro-v2's commands as ouro ones", () => {
  it.each([
    ["ouro-v2 doctor --agent ada", "ouro doctor --agent ada"],
    ["ouro-v2 doctor --bundle /b/ada.ouro --fix", "ouro repair --agent ada"],
    ["ouro-v2 doctor --fix --probe", "ouro repair --agent ada"],
    ["ouro-v2 restart", "ouro restart --agent ada"],
    ["ouro-v2 restart --agent bo", "ouro restart --agent bo"],
    ["ouro-v2 models --bundle /b/ada.ouro --use nope --lane outward", "ouro models --use nope --lane outward --agent ada"],
    ["ouro-v2 models --bundle '/a b/ada.ouro' --use 'my model'", "ouro models --use 'my model' --agent ada"],
    ["ouro-v2 backup list", "ouro backup list --agent ada"],
    ["ouro-v2 up", "ouro up --agent ada"],
    ["ouro-v2 down", "ouro stop --agent ada"],
    ["ouro-v2 status --bundle /b/ada.ouro", "ouro status --agent ada"],
    ["ouro-v2 chat", "ouro chat ada"],
    ["ouro-v2 clone https://x.example/ada.git --agent ada", "ouro clone https://x.example/ada.git --agent ada"],
    ["ouro-v2 clone '/My Drive/ada.git' --agent ada", "ouro clone '/My Drive/ada.git' --agent ada"],
    ["ouro-v2 update", "ouro update"],
    ["ouro-v2 update --check", "ouro update --check"],
    ["ouro-v2 connect-messages", "ouro connect-messages"],
    ["ouro-v2 time-turns", "ouro time-turns"],
    ["ouro-v2 time-turns --count 100", "ouro time-turns --count 100"],
    ["ouro-v2 auth --bundle /b/ada.ouro --provider minimax --credential-stdin", "ouro auth --agent ada --provider minimax --api-key-file /dev/stdin"],
    ["ouro-v2 auth --provider github-copilot", "ouro auth --agent ada --provider github-copilot"],
  ])("%s becomes %s, which ouro takes", (v2, instead) => {
    expect(sayOuro(`run \`${v2}\` first`, "ada")).toBe(`run \`${instead}\` first`)
    expect(sayOuro(`To put it back: ${v2}\nDone.`, "ada")).toBe(`To put it back: ${instead}\nDone.`)
    const gated = gateCommandArgs(words(instead).slice(1))
    expect(gated).toMatchObject({ kind: "pass" })
    expect(() => parseOuroCommand((gated as { args: string[] }).args)).not.toThrow()
  })

  it.each([
    "ouro-v2 doctor --agent ada --json",
    "ouro-v2 doctor --probe",
    "ouro-v2 doctor --all --tell",
    "ouro-v2 update --version v2-alpha.80",
    "ouro-v2 up --foreground",
    "ouro-v2 chat --session pay",
    "ouro-v2 auth --provider tavily --credential-stdin",
    "ouro-v2 auth --provider github-copilot --credential-stdin",
    "ouro-v2 rollback",
    "ouro-v2 clone https://x.example/ada.git --agent <another name>",
    "ouro-v2 restart --bundle",
    "ouro-v2 restart --bundle /b/bo.ouro",
    "ouro-v2 --version",
    "ouro-v2 '",
  ])("leaves %s alone: ouro has nothing that does the same", (v2) => {
    expect(sayOuro(`run \`${v2}\``, "ada")).toBe(`run \`${v2}\``)
  })

  it.each(["start the copy on attic with `ouro-v2 up` there", "run `ouro-v2 update` on attic; a copy in a container", "run `ouro-v2 up` on its machine"])("leaves a command for another machine alone, which may have no ouro: %s", (said) => {
    expect(sayOuro(said, "ada")).toBe(said)
  })

  it("quotes a name that needs it, and leaves ouro-v2 alone where it names the program", () => {
    expect(sayOuro("`ouro-v2 restart`", "my agent")).toBe("`ouro restart --agent 'my agent'`")
    const said = "ouro-v2, daemon and senses run 04ef267dc; `ouro-v2`'s hourly update job does it"
    expect(sayOuro(said, "ada")).toBe(said)
  })
})

describe("what ouro passes on from ouro-v2", () => {
  const folders: string[] = []
  afterEach(() => {
    vi.restoreAllMocks()
    for (const folder of folders.splice(0)) fs.rmSync(folder, { recursive: true, force: true })
  })

  /** Runs a stand-in ouro-v2 whose script is `script`, and gives what reached the terminal through `ouro`. */
  async function passedOn(name: string, args: string[], script: string): Promise<{ out: string; err: string; exitCode: number | null }> {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), "say-ouro-"))
    folders.push(folder)
    fs.writeFileSync(path.join(folder, "ouro-v2"), `#!/bin/sh\n${script}\n`, { mode: 0o755 })
    const out = vi.spyOn(process.stdout, "write").mockReturnValue(true)
    const err = vi.spyOn(process.stderr, "write").mockReturnValue(true)
    const exitCode = await runV2Command(name, args, { searchPath: folder, homeDir: folder })
    const text = { out: out.mock.calls.map(([chunk]) => String(chunk)).join(""), err: err.mock.calls.map(([chunk]) => String(chunk)).join("") }
    vi.restoreAllMocks()
    return { ...text, exitCode }
  }

  it.skipIf(process.platform === "win32")("names ouro commands on both outputs, whole lines and unfinished ones, and keeps the exit code", async () => {
    const said = await passedOn("models", ["models", "--bundle", "/b/ada.ouro"], "printf 'caf\\303'; sleep 0.2; printf '\\251\\nPut it back: ouro-v2 models --use m --bundle /b/ada.ouro'; echo 'say `ouro-v2 restart`' >&2; exit 4")
    expect(said).toMatchObject({ out: "café\nPut it back: ouro models --use m --agent ada", exitCode: 4 })
    expect(said.err).toContain("say `ouro restart --agent ada`\n")
  })

  it.skipIf(process.platform === "win32")("gives a clone's next steps as commands a new computer's first terminal can run", async () => {
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "say-ouro-home-"))
    folders.push(home)
    fs.mkdirSync(path.join(home, ".ouro-cli", "bin"), { recursive: true })
    fs.writeFileSync(path.join(home, ".ouro-cli", "bin", "ouro"), "")
    vi.stubEnv("PATH", "")
    vi.stubEnv("HOME", home)
    try {
      const said = await passedOn("clone", ["clone", "/r/ada.git", "--agent", "ada"], "echo 'run `ouro vault unlock --agent ada` here, then run `ouro-v2 clone /r/ada.git --agent ada` again' >&2; exit 1")
      expect(said.err).toContain("run `~/.ouro-cli/bin/ouro vault unlock --agent ada` here, then run `~/.ouro-cli/bin/ouro clone /r/ada.git --agent ada` again")
      expect(said.exitCode).toBe(1)
    } finally {
      vi.unstubAllEnvs()
    }
  })

  // Its output goes straight to this process's own, so there is nothing for the stand-ins to see.
  it.skipIf(process.platform === "win32").each([
    ["models", ["models", "--json", "--bundle", "/b/ada.ouro"]],
    ["sessions", ["sessions", "--show", "cli", "--bundle", "/b/ada.ouro"]],
    ["models", ["models"]],
    ["models", ["models", "--bundle"]],
  ])("passes %s %j on untouched: a script reads it, or it is an agent's own words", async (name, args) => {
    expect(await passedOn(name, args, "exit 0")).toMatchObject({ out: "", exitCode: 0 })
  })
})
