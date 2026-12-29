import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { askForProvider, commandsHere, providerNamed } from "../../../heart/daemon/hatch-prompts"
import { ouroHere, V2_PROVIDERS } from "../../../heart/daemon/v2-daemon"

describe("which provider a new person means", () => {
  it.each([
    ["2", "openai-codex"],
    ["openai-codex", "openai-codex"],
    ["OpenAI Codex", "openai-codex"],
    [" openai ", "openai-codex"],
    ["GitHub Copilot", "github-copilot"],
    ["claude", "anthropic"],
    ["0", null],
    ["9", null],
    ["", null],
    ["grok", null],
  ])("reads %j as %j", (answer, provider) => expect(providerNamed(answer, V2_PROVIDERS)).toBe(provider))

  it("asks again after an empty, unknown or unoffered answer", async () => {
    const answers = ["", "opnai", "azure", "OpenAI Codex"]
    const said: string[] = []
    const ask = vi.fn(async () => answers.shift()!)
    expect(await askForProvider(ask, (text) => said.push(text), V2_PROVIDERS)).toBe("openai-codex")
    expect(ask).toHaveBeenCalledTimes(4)
    expect(said[0]).toBe("Which provider should it use?\n  1. Anthropic\n  2. OpenAI Codex\n  3. GitHub Copilot\n  4. MiniMax")
    expect(said.slice(1)).toEqual([expect.stringContaining('"opnai" isn\'t one of these'), expect.stringContaining('"azure" isn\'t one of these')])
  })

  it("lets the person leave", async () => {
    expect(await askForProvider(async () => "Q", () => undefined, V2_PROVIDERS)).toBeNull()
  })
})

describe("how ouro runs in this terminal", () => {
  let home = ""
  beforeEach(() => { home = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-here-")) })
  afterEach(() => fs.rmSync(home, { recursive: true, force: true }))
  const put = (...parts: string[]): string => {
    const file = path.join(home, ...parts)
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, "")
    return path.dirname(file)
  }

  it("is the whole path until a terminal has ouro on its PATH", () => {
    const bin = put(".ouro-cli", "bin", "ouro")
    const npx = put("npx", "node_modules", ".bin", "ouro")
    expect(ouroHere({ homeDir: home, searchPath: npx, platform: "linux" })).toBe("~/.ouro-cli/bin/ouro")
    expect(ouroHere({ homeDir: home, searchPath: [npx, bin].join(path.delimiter), platform: "linux" })).toBe("ouro")
  })

  it("is the whole path in a terminal with no PATH", () => {
    put(".ouro-cli", "bin", "ouro")
    vi.stubEnv("PATH", undefined)
    try {
      expect(ouroHere({ homeDir: home, platform: "linux" })).toBe("~/.ouro-cli/bin/ouro")
    } finally {
      vi.unstubAllEnvs()
    }
  })

  it("is ouro on Windows, where npx installs none", () => {
    put(".ouro-cli", "bin", "ouro")
    expect(ouroHere({ homeDir: home, searchPath: "", platform: "win32" })).toBe("ouro")
  })

  it("replaces only commands", () => {
    expect(commandsHere("Ada: ouro updates itself. See: ouro doctor --agent Ada, or `ouro up`\nouro status", "~/o")).toBe("Ada: ouro updates itself. See: ~/o doctor --agent Ada, or `~/o up`\n~/o status")
    expect(commandsHere("run `ouro vault unlock --agent Ada` on each of them, then `ouro use --agent Ada` here", "~/o")).toBe("run `ouro vault unlock --agent Ada` on each of them, then `~/o use --agent Ada` here")
  })

  it("is ouro where npx installed nothing", () => expect(ouroHere({ homeDir: home, searchPath: "", platform: "linux" })).toBe("ouro"))
})
