import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it } from "vitest"

import { readAgentConfigForAgent } from "../../heart/auth/auth-flow"
import { loadAgentConfig } from "../../heart/identity"
import { writeAgentConfigFile } from "../../heart/lane-keys"

const roots: string[] = []
const lane = (model: string) => ({ provider: "anthropic", model })

function bundle(agentJson: Record<string, unknown>, bundleMeta?: Record<string, unknown>): { bundlesRoot: string; configPath: string; read: () => unknown } {
  const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-lane-keys-"))
  roots.push(bundlesRoot)
  const configPath = path.join(bundlesRoot, "slugger.ouro", "agent.json")
  fs.mkdirSync(path.dirname(configPath))
  fs.writeFileSync(configPath, JSON.stringify(agentJson))
  if (bundleMeta) fs.writeFileSync(path.join(path.dirname(configPath), "bundle-meta.json"), JSON.stringify(bundleMeta))
  return { bundlesRoot, configPath, read: () => JSON.parse(fs.readFileSync(configPath, "utf-8")) }
}

afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

describe("agent.json lanes when a turn loads them", () => {
  const load = (agentJson: Record<string, unknown>, bundleMeta?: Record<string, unknown>) => {
    const { configPath } = bundle({ version: 2, ...agentJson }, bundleMeta)
    return loadAgentConfig({ agentName: "slugger", agentRoot: path.dirname(configPath) })
  }

  it("takes ouro-v2's names, as Doctor and `ouro use` do", () => {
    expect(load({ outward: lane("o"), inner: lane("i") })).toMatchObject({ humanFacing: lane("o"), agentFacing: lane("i") })
  })

  it("refuses an ouro-v2 agent by saying where it runs, not by asking for lanes it has", () => {
    const v2 = { engine: "rust-v2" }
    expect(() => load({ outward: lane("o"), inner: lane("i") }, v2)).toThrow(/runs on ouro-v2, so v1 can't run it\. Restart the MCP server/)
    expect(() => load({ outward: lane("o"), inner: lane("i"), humanFacing: lane("o") }, v2)).toThrow("runs on ouro-v2")
    expect(load({ outward: lane("o"), humanFacing: lane("h"), agentFacing: lane("a") }, v2)).toMatchObject({ humanFacing: lane("h"), agentFacing: lane("a") })
  })

  it.each([
    ["humanFacing", "outward", { agentFacing: lane("private-model") }],
    ["agentFacing", "inner", { humanFacing: lane("private-model") }],
    ["humanFacing", "outward", { inner: lane("private-model") }],
    ["agentFacing", "inner", { outward: lane("private-model") }],
  ])("names a missing %s and the command that sets it, without the file's own values", (field, laneName, agentJson) => {
    let message = ""
    try { load(agentJson) } catch (error) { message = (error as Error).message }
    expect(message).toContain(`must include ${field} as { provider, model }. Set it with: ouro use --agent slugger --lane ${laneName} --provider <provider> --model <model>`)
    expect(message).not.toContain("private-model")
  })
})

describe("agent.json lanes under ouro-v2's names", () => {
  it("reads outward and inner, preferring them over v1's names as ouro-v2 does", () => {
    const { bundlesRoot } = bundle({ version: 2, outward: lane("o"), inner: lane("i"), humanFacing: lane("stale") })
    const { config } = readAgentConfigForAgent("slugger", bundlesRoot)
    expect(config.humanFacing).toEqual(lane("o"))
    expect(config.agentFacing).toEqual(lane("i"))
  })

  it.each([["outward", "inner"], ["humanFacing", "agentFacing"]])("reads %s and %s without a version and leaves the file as it was", (outward, inner) => {
    const agentJson = { [outward]: lane("o"), [inner]: lane("i") }
    const { bundlesRoot, read } = bundle(agentJson)
    expect(readAgentConfigForAgent("slugger", bundlesRoot).config.humanFacing).toEqual(lane("o"))
    expect(read()).toEqual(agentJson)
  })

  it.each<[string, Record<string, unknown>, Record<string, unknown>]>([
    ["only ouro-v2's names", { outward: lane("o"), inner: lane("i") }, { outward: lane("new"), inner: lane("i") }],
    ["only v1's names", { humanFacing: lane("o"), agentFacing: lane("i") }, { humanFacing: lane("new"), agentFacing: lane("i") }],
    [
      "both, updating v1's name only for the lane that changed",
      { outward: lane("o"), humanFacing: lane("old"), inner: lane("i"), agentFacing: lane("old") },
      { outward: lane("new"), humanFacing: lane("new"), inner: lane("i"), agentFacing: lane("old") },
    ],
    ["one lane each way", { outward: lane("o"), agentFacing: lane("i") }, { outward: lane("new"), agentFacing: lane("i") }],
  ])("writes a changed lane back to a file with %s", (_name, before, after) => {
    const { bundlesRoot, configPath, read } = bundle({ version: 2, ...before })
    const { config } = readAgentConfigForAgent("slugger", bundlesRoot)
    writeAgentConfigFile(configPath, { ...config, humanFacing: lane("new") })
    expect(read()).toEqual({ version: 2, ...after })
  })

  it("keeps senses and settings only ouro-v2 knows when a lane changes", () => {
    const senses = { imessage: { enabled: true }, voice: { enabled: true, port: 4100 } }
    const { bundlesRoot, configPath, read } = bundle({ version: 2, humanFacing: lane("o"), agentFacing: lane("i"), senses })
    const { config } = readAgentConfigForAgent("slugger", bundlesRoot, "checked")
    writeAgentConfigFile(configPath, { ...config, humanFacing: lane("new") })
    expect(read()).toMatchObject({ humanFacing: lane("new"), agentFacing: lane("i") })
    expect((read() as { senses: unknown }).senses).toEqual(senses)
  })

  it("drops a disabled Workbench entry and keeps an enabled one", () => {
    for (const enabled of [true, false]) {
      const { bundlesRoot, configPath, read } = bundle({ version: 2, outward: lane("o"), inner: lane("i"), senses: { workbench: { enabled } } })
      writeAgentConfigFile(configPath, readAgentConfigForAgent("slugger", bundlesRoot, "checked").config)
      expect((read() as { senses: unknown }).senses).toEqual(enabled ? { workbench: { enabled } } : {})
    }
  })

  it.each([{ outward: lane("o"), inner: lane("i") }, { humanFacing: lane("o"), agentFacing: lane("i"), providerFallback: { outward: [], inner: [] } }])(
    "reads the sense shapes only ouro-v2 takes (%o)", (agentJson) => {
      const { bundlesRoot } = bundle({ version: 2, ...agentJson, senses: { teams: true, bluebubbles: { port: 1 } } })
      expect(readAgentConfigForAgent("slugger", bundlesRoot).config.senses).toMatchObject({ teams: { enabled: true }, bluebubbles: { enabled: false } })
    })

  it("reads those shapes under v1's lane names when the bundle says it runs on ouro-v2", () => {
    const agentJson = { version: 2, humanFacing: lane("o"), agentFacing: lane("i"), senses: { teams: true } }
    expect(readAgentConfigForAgent("slugger", bundle(agentJson, { engine: "rust-v2" }).bundlesRoot).config.senses.teams.enabled).toBe(true)
    expect(() => readAgentConfigForAgent("slugger", bundle(agentJson).bundlesRoot)).toThrow("invalid senses.teams")
  })

  it("doesn't choose lanes for an ouro-v2 agent that has none", () => {
    const { bundlesRoot, read } = bundle({ enabled: true }, { engine: "rust-v2" })
    readAgentConfigForAgent("slugger", bundlesRoot)
    expect(read()).toEqual({ enabled: true })
  })

  it("still refuses a sense that is neither on, off nor settings", () => {
    const { bundlesRoot } = bundle({ version: 2, outward: lane("o"), inner: lane("i"), senses: { teams: "yes" } })
    expect(() => readAgentConfigForAgent("slugger", bundlesRoot)).toThrow("invalid senses.teams")
  })
})
