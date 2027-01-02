import * as path from "node:path"
import { createRequire } from "node:module"
import { describe, expect, it } from "vitest"

const { guideProblems, scenarioTitles } = createRequire(import.meta.url)(
  path.resolve(__dirname, "../../../scripts/living-guide-gate.cjs"),
) as {
  guideProblems: (guide: string, titles: Map<string, string>) => string[]
  scenarioTitles: (runner: string) => Map<string, string>
}

const titles = scenarioTitles('TITLES = {\n    "C": "A reply stays in its chat",\n    "AD": "Two messages reach the next step",\n}\n')
const cite = (id: string, title: string) => `[${id}](../engine/tools/lived-in/README.md#scenarios "${title}")`
const guide = (claim: string) => `# Living with an agent\n\nWho it's for.\n\n## How to ask\n\n- ${claim}\n`

describe("living guide gate", () => {
  it("passes claims that name current scenarios", () => {
    expect(guideProblems(guide(`Write again. ${cite("AD", "Two messages reach the next step")} ${cite("C", "A reply stays in its chat")}`), titles)).toEqual([])
  })

  it("reads the titles in a checkout with Windows line endings", () => {
    expect(scenarioTitles('TITLES = {\r\n    "C": "A reply stays in its chat",\r\n}\r\n')).toEqual(new Map([["C", "A reply stays in its chat"]]))
  })

  it("fails a claim that names no scenario", () => {
    expect(guideProblems(guide("Write again."), titles)).toEqual([expect.stringContaining("docs/living-with-it.md:7: this claim names no scenario")])
  })

  it("fails a claim whose scenario is gone, even beside one that isn't", () => {
    expect(guideProblems(guide(`Write again. ${cite("C", "A reply stays in its chat")} ${cite("Q", "Gone")}`), titles)).toEqual([expect.stringContaining("scenario Q is gone")])
  })

  it("fails a claim whose scenario now shows something else, or that leaves its title out", () => {
    const changed = [expect.stringContaining('scenario AD is now "Two messages reach the next step"')]
    expect(guideProblems(guide(`Write again. ${cite("AD", "One message waits")}`), titles)).toEqual(changed)
    expect(guideProblems(guide("Write again. [AD](../engine/tools/lived-in/README.md#scenarios)"), titles)).toEqual(changed)
  })

  it("fails a mistyped scenario link beside a good one", () => {
    const good = cite("C", "A reply stays in its chat")
    for (const bad of [good.replace("[C]", "[c]"), good.replace("README", "REDME"), "[C]"]) {
      expect(guideProblems(guide(`Write again. ${good} ${bad}`), titles)).toEqual([expect.stringContaining("a scenario link isn't in the form")])
    }
  })

  it("fails a guide with no claims, and a runner whose titles it can't read", () => {
    expect(guideProblems("# Living with an agent\n", titles)).toEqual([expect.stringContaining("has no claims")])
    expect(() => scenarioTitles("SCENARIOS = {}\n")).toThrow("Found no scenario titles")
  })
})
