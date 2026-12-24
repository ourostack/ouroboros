import { describe, expect, it } from "vitest"

import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { parseOuroCommand } from "../../../heart/daemon/cli-parse"

/** What ouro says to a typed line: its own gate first, then the parser. */
function refusal(args: string[]): { code?: string; message: string } {
  const gated = gateCommandArgs(args)
  if (gated.kind !== "pass") return { message: JSON.stringify(gated) }
  try {
    return { message: `parsed: ${JSON.stringify(parseOuroCommand(gated.args))}` }
  } catch (error) {
    return error as { code?: string; message: string }
  }
}

const TO_USE = "--lane <outward|inner> --provider <provider> --model <model>"

describe("removed commands", () => {
  it.each([
    [["config", "models", "--agent", "ada"], "config models", "ouro models --agent ada"],
    [["config", "models", "--json"], "config models", "ouro models"],
    [["config", "model", "--agent", "ada", "gpt-5", "--facing", "agent"], "config model", `ouro use --agent ada ${TO_USE}`],
    [["config"], "config", `ouro use ${TO_USE}`],
    [["auth", "switch", "--provider", "azure", "--facing", "human"], "auth switch", `ouro use ${TO_USE}`],
    [["auth", "--switch", "--agent", "ada", "--provider", "azure"], "auth switch", `ouro use --agent ada ${TO_USE}`],
    [["inner", "--agent", "ada"], "inner", "ouro private status --agent ada"],
    [["--agent", "ada", "inner"], "inner", "ouro private status --agent ada"],
    [["provider", "check", "--agent", "ada", "--lane", "inner"], "provider check", "ouro check --agent ada --lane <outward|inner>"],
    [["work", "gauntlet", "--agent", "ada", "--format", "json"], "work gauntlet", "ouro work sentinel --agent ada"],
    [["task", "done", "t1", "--agent", "ada"], "task done", "ouro desk task done <track>/<slug> --pr <url> --agent ada"],
    [["task", "archive", "t1"], "task archive", "ouro desk task archive <track>/<slug>"],
    [["task", "show", "t1"], "task show", "ouro desk task show <track>/<slug>"],
    [["task", "list", "--agent", "ada"], "task", "ouro desk task list --agent ada"],
    [["task", "board"], "task", "ouro desk task list"],
    [["task", "new", "--track", "t", "--title", "x"], "task new", "ouro desk task new <track>/<slug>"],
    [["help", "config", "model"], "config model", `ouro use ${TO_USE}`],
    [["auth", "switch", "--help"], "auth switch", `ouro use ${TO_USE}`],
    [["inner", "-h"], "inner", "ouro private status"],
  ])("says what to run instead of %j", (args, was, run) => {
    expect(refusal(args)).toMatchObject({ code: "unknown-door", message: `\`ouro ${was}\` was removed. Run this instead: ${run}` })
  })

  it.each([
    ["ouro use --agent ada --lane inner --provider azure --model gpt-5"],
    ["ouro models --agent ada"],
    ["ouro private status --agent ada"],
    ["ouro check --agent ada --lane inner"],
    ["ouro work sentinel --agent ada"],
    ["ouro desk task list --agent ada"],
    ["ouro desk task new track/t1"],
    ["ouro desk task archive track/t1"],
    ["ouro desk task show track/t1"],
    ["ouro desk task done track/t1 --pr https://github.com/o/r/pull/1 --agent ada"],
  ])("sends people to a line ouro takes: %s", (line) => {
    expect(refusal(line.split(" ").slice(1)).message).toMatch(/^parsed: /)
  })

  it("still takes the commands beside them", () => {
    expect(parseOuroCommand(["auth", "--agent", "switch"])).toMatchObject({ kind: "auth.run", agent: "switch" })
    expect(parseOuroCommand(["provider", "refresh", "--agent", "ada"])).toMatchObject({ kind: "provider.refresh" })
    expect(parseOuroCommand(["desk", "task", "list"])).toMatchObject({ kind: "desk" })
  })
})
