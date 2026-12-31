import { readFileSync } from "fs"
import { runInNewContext } from "vm"
import { describe, expect, it } from "vitest"

const workflow = readFileSync(".github/workflows/moments.yml", "utf8").replaceAll("\r\n", "\n")
const jobs = ["saved-asks", "moment", "passing-asks", "lookup", "many-asks", "planted-words"]

function selected(event: string, scenario: string, play: string) {
  const values: Record<string, string> = {
    "github.event_name": event,
    "inputs.scenario": scenario,
    "inputs.play": play,
  }
  return jobs.filter((job) => {
    const block = workflow.split(`\n  ${job}:\n`)[1]?.split(/\n  \S/)[0]
    const conditions = block?.match(/^    if: .+$/gm)
    if (conditions?.length !== 1) throw new Error(`${job} needs exactly one job condition`)
    const condition = conditions[0].slice("    if: ".length).replace(
      /(github\.event_name|inputs\.(?:scenario|play)) (==|!=) '([^']*)'/g,
      (_, name: string, operator: string, value: string) =>
        String((values[name] === value) === (operator === "==")),
    )
    if (!/^(?:true|false|\s|\(|\)|&&|\|\|)+$/.test(condition)) {
      throw new Error(`Unrecognised job condition: ${condition}`)
    }
    return runInNewContext(condition) === true
  })
}

describe("moments workflow selection", () => {
  it.each([
    ["moments", "moment"],
    ["passing-asks", "passing-asks"],
    ["shared-login", "lookup"],
    ["planted-words", "planted-words"],
    ["many-asks", "many-asks"],
  ])("keeps the existing %s menu choice isolated", (play, job) => {
    expect(workflow).toContain("options: [moments, passing-asks, shared-login, planted-words, many-asks]")
    expect(selected("workflow_dispatch", "tools", play)).toEqual([job])
  })

  it("runs only saved-ask comparisons for that scenario, regardless of the other menu", () => {
    for (const play of ["moments", "passing-asks", "shared-login", "planted-words", "many-asks"]) {
      expect(selected("workflow_dispatch", "saved-asks", play)).toEqual(["saved-asks"])
    }
  })

  it("retains every existing pull-request stand-in beside the saved-ask stand-in", () => {
    expect(selected("pull_request", "", "")).toEqual(jobs)
  })
})
