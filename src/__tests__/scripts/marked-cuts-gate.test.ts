import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { execFileSync } from "node:child_process"

import { afterEach, describe, expect, it, vi } from "vitest"

const { checkCuts, findCuts, runCli } = require(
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

  it("fails only the cuts a change adds, not those it moves or renames around", () => {
    const was = findCuts("a.rs", "fn a() {\n    x.take(2);\n}\nfn b() {\n    y.take(3);\n}")
    const added = (file: string, source: string) => checkCuts(was, findCuts(file, source)).map((error: string) => error.split(": how ")[0])
    expect(added("a.rs", "fn b() {\n    y.take(3);\n}\nfn renamed() {\n    x.take(2);\n}")).toEqual([])
    expect(added("moved.rs", "fn a() {\n    x.take(2);\n}")).toEqual([])
    expect(added("a.rs", "fn a() {\n    z.truncate(9);\n}")).toEqual(["a.rs:2: a"])
    expect(added("a.rs", "fn new() {\n    x.take(2);\n}\nfn a() {\n    x.take(2);\n}")).toEqual(["a.rs:2: new"])
  })

  it("reads files with Windows line endings the same", () => {
    expect(unsaid("x.take(2); // told: the count above\r\n#[cfg(test)]\r\nmod tests {\r\n}\r\nfn after() { x.take(3); }\r\n")).toEqual(["after:5"])
  })

  it("answers for its own cuts from the command line, and not for those of the change ahead in the queue", () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "marked-cuts-"))
    const core = path.join(root, "engine/crates/ouro-core/src")
    const screen = path.join(root, "engine/crates/ouro-cli/src")
    for (const dir of [core, screen]) fs.mkdirSync(dir, { recursive: true })
    const git = (...args: string[]) => execFileSync("git", ["-c", "user.name=a", "-c", "user.email=a@example.com", ...args], { cwd: root, encoding: "utf8" }).trim()
    const commit = () => { git("add", "."); git("commit", "-qm", "a"); return git("rev-parse", "HEAD") }
    const said: string[] = []
    vi.spyOn(console, "log").mockImplementation((line) => { said.push(line) })
    vi.spyOn(console, "error").mockImplementation((line) => { said.push(line) })

    git("init", "-q")
    fs.writeFileSync(path.join(core, "a.rs"), "fn a() {\n    x.take(2);\n}\n")
    git("update-ref", "refs/remotes/origin/main", commit())
    git("mv", "engine/crates/ouro-core/src/a.rs", "engine/crates/ouro-core/src/moved.rs")
    fs.writeFileSync(path.join(screen, "a.rs"), "fn drawn() {\n    x.take(2);\n}\n")
    commit()
    expect(runCli(root, {})).toBe(0)

    fs.writeFileSync(path.join(core, "ahead.rs"), "fn b() {\n    x.truncate(2);\n}\n")
    const ahead = commit()
    expect(runCli(root, {})).toBe(1)
    expect(said.join("\n")).toContain("engine/crates/ouro-core/src/ahead.rs:2: b: how does whoever reads this")

    const event = path.join(root, "event.json")
    fs.writeFileSync(event, JSON.stringify({ merge_group: { base_sha: ahead } }))
    const queue = { GITHUB_EVENT_NAME: "merge_group", GITHUB_EVENT_PATH: event }
    expect(runCli(root, queue)).toBe(0)
    fs.appendFileSync(path.join(core, "ahead.rs"), "fn c() {\n    x.take(3);\n}\n")
    expect(runCli(root, queue)).toBe(1)

    git("checkout", "-qf", "-b", "stacked", ahead)
    fs.writeFileSync(path.join(core, "own.rs"), "fn c() {}\n")
    commit()
    expect(runCli(root, { GITHUB_EVENT_NAME: "pull_request" })).toBe(0)
    fs.rmSync(root, { recursive: true })
  })
})
