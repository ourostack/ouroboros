import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { execFileSync } from "node:child_process"

import { afterEach, describe, expect, it, vi } from "vitest"

const { checkCuts, findCuts, runCli, shrink } = require(
  path.resolve(__dirname, "../../../scripts/marked-cuts-gate.cjs"),
)

type Cut = { name: string; line: number; said: boolean }
const unsaid = (source: string) => findCuts("a.rs", source).filter((cut: Cut) => !cut.said).map((cut: Cut) => `${cut.name}:${cut.line}`)

describe("marked cuts gate", () => {
  afterEach(() => { vi.restoreAllMocks() })

  it("finds each place that leaves something out, by the function it is in", () => {
    expect(unsaid([
      "pub(crate) async fn shown(text: &str) -> String {",
      "    text.chars().take(120).collect()",
      "}",
      "fn latest(lines: &mut Vec<String>) {",
      "    lines.drain(..over);",
      "    lines.truncate(",
      "        MOST,",
      "    );",
      "}",
    ].join("\n"))).toEqual(["shown:2", "latest:5", "latest:6"])
  })

  it("leaves alone what cuts nothing, and tests, but reads on after them", () => {
    expect(unsaid([
      "let held = self.slot.take();",
      "let all = lines.drain(..).collect();",
      "let file = OpenOptions::new().write(true).truncate(true);",
      "let ours = self.take(len);",
      "// text.chars().take(9)",
      "#[cfg(test)]",
      "mod tests {",
      "    fn few() { all.take(3) }",
      "}",
      "fn after() { all.take(3) }",
    ].join("\n"))).toEqual(["after:10"])
  })

  it("accepts a cut that says how its reader learns of it, beside it or above its statement", () => {
    expect(unsaid("lines.truncate(9); // told: the count above them")).toEqual([])
    expect(unsaid("// Only the latest.\n// unseen: a cache no model reads\nlet few = all\n    .iter()\n    .take(9);")).toEqual([])
    expect(unsaid("let few = all\n    .iter()\n    // told: a line says how many\n    .take(9);")).toEqual([])
  })

  it("refuses a comment that doesn't say how, or that belongs to something else", () => {
    expect(unsaid("// The latest few.\nlines.truncate(9);")).toEqual(["(no function):2"])
    expect(unsaid("// told: yes\nlines.truncate(9);")).toEqual(["(no function):2"])
    expect(unsaid("// told: the count above them\nlet a = 1;\nlines.truncate(9);")).toEqual(["(no function):3"])
    expect(unsaid("// told: the count above them\n\nlines.truncate(9);")).toEqual(["(no function):3"])
  })

  it("fails a cut the list doesn't have and a settled one it still has, and never lets the list grow", () => {
    const cuts = findCuts("a.rs", "fn a() {\n    x.take(2);\n}\nfn b() {\n    x.take(2);\n}")
    expect(checkCuts(cuts, { "a.rs": { a: 1, b: 1 } })).toEqual({ errors: [], left: 2 })
    expect(checkCuts(cuts, { "a.rs": { a: 1, b: 2 }, "gone.rs": { c: 1 } }).errors).toEqual([
      "a.rs: b is settled; take it off docs/unmarked-cuts.json (--write does it)",
      "gone.rs: c is settled; take it off docs/unmarked-cuts.json (--write does it)",
    ])
    expect(checkCuts(cuts, { "a.rs": { a: 1 } }).errors)
      .toEqual(["a.rs:5: b: how does whoever reads this learn that something is missing?"])
    expect(checkCuts(cuts, {}).errors).toHaveLength(2)
    expect(shrink(cuts, { "a.rs": { a: 2, old: 1 }, "gone.rs": { c: 1 } })).toEqual({ "a.rs": { a: 1 } })
  })

  it("passes, shrinks and fails from the command line", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "marked-cuts-"))
    const list = path.join(root, "docs/unmarked-cuts.json")
    const code = path.join(root, "engine/crates/ouro-core/src/a.rs")
    const screen = path.join(root, "engine/crates/ouro-cli/src/a.rs")
    for (const file of [list, code, screen]) fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(code, "fn a() {\n    x.take(2);\n}\n")
    fs.writeFileSync(screen, "fn drawn() {\n    x.take(2);\n}\n")
    fs.writeFileSync(list, JSON.stringify({ "engine/crates/ouro-core/src/a.rs": { a: 1, old: 1 } }))
    execFileSync("git", ["init", "-q"], { cwd: root })
    execFileSync("git", ["add", "."], { cwd: root })
    const said: string[] = []
    vi.spyOn(console, "log").mockImplementation((line) => { said.push(line) })
    vi.spyOn(console, "error").mockImplementation((line) => { said.push(line) })

    expect(runCli([], root)).toBe(1)
    expect(runCli(["--write"], root)).toBe(0)
    expect(JSON.parse(fs.readFileSync(list, "utf8"))).toEqual({ "engine/crates/ouro-core/src/a.rs": { a: 1 } })
    fs.appendFileSync(code, "fn b() {\n    x.truncate(2);\n}\n")
    expect(runCli(["--write"], root)).toBe(1)
    expect(said.join("\n")).toContain("engine/crates/ouro-core/src/a.rs:5: b: how does whoever reads this")
    fs.rmSync(root, { recursive: true })
  })
})
