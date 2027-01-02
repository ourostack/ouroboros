import * as fs from "node:fs"
import * as path from "node:path"
import { describe, expect, it } from "vitest"
import { CLI_COMMANDS } from "../../../heart/daemon/cli-manifest"

const read = (file: string) => fs.readFileSync(path.join(__dirname, "../../../..", file), "utf-8")
const inTicks = (text: string) => [...text.matchAll(/`([^`]+)`/gu)].map(([, name]) => name!)

const engine = read("engine/crates/ouro-cli/src/lib.rs")
const declared = [...engine.matchAll(/^ {8}name: "([^"]+)",\n {8}aliases: &\[([^\]]*)\],$/gmu)]
const inOuroV2 = declared.flatMap(([, name, aliases]) => [name!, ...[...aliases!.matchAll(/"([^"]+)"/gu)].map(([, alias]) => alias!)])
const inOuro = CLI_COMMANDS.flatMap(({ name, ax }) => [name, ...(ax?.aliases ?? [])])

const rows = read("docs/migrations/one-ouro-command.md").split("\n").filter((line) => line.startsWith("| `")).map((line) => {
  const [, commands, fate, notes] = line.split("|").map((cell) => cell.trim())
  return { commands: inTicks(commands!), fate: fate!, notes: notes! }
})
const listed = rows.flatMap(({ commands }) => commands)

describe("the table of every command, docs/migrations/one-ouro-command.md", () => {
  it("has each command of either program once, and no others", () => {
    // A declaration written another way would otherwise go unseen.
    expect(declared.length).toBe([...engine.matchAll(/^ {8}name: "/gmu)].length)
    const either = [...new Set([...inOuro, ...inOuroV2])]
    expect(either.filter((name) => !listed.includes(name)), "missing from the table").toEqual([])
    expect(listed.filter((name) => !either.includes(name)), "in the table, and in neither program").toEqual([])
    expect(listed.filter((name, at) => listed.indexOf(name) !== at), "in the table twice").toEqual([])
  })

  it("agrees with what ouro-v2 has", () => {
    const done = rows.filter(({ fate }) => fate === "In ouro-v2").flatMap(({ commands }) => commands)
    expect(done.sort()).toEqual([...inOuroV2].sort())
    for (const { commands, fate, notes } of rows) {
      const becomes = /^Becomes `([^`]+)`$/u.exec(fate)?.[1]
      if (becomes) expect(inOuroV2, `what ${commands[0]} becomes`).toContain(becomes)
      else expect(["In ouro-v2", "To build", "Goes"], commands[0]).toContain(fate)
      if (fate === "Goes") expect(notes, `why ${commands[0]} goes`).not.toBe("")
    }
  })
})
