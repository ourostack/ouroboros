import * as fs from "node:fs"
import * as path from "node:path"
import { describe, expect, it } from "vitest"

describe("reaching an agent from Orca", () => {
  it("names why Orca mail fails, the command that reaches the agent, and where a late reply is", () => {
    const readme = fs.readFileSync(path.resolve(process.cwd(), "README.md"), "utf-8")
    const start = readme.indexOf("### Reaching an agent from Orca or a script")
    expect(start).toBeGreaterThan(-1)
    const section = readme.slice(start, readme.indexOf("\n## ", start))

    expect(section).toContain("`orca orchestration send --to <agent>` fails with `terminal_not_found`")
    expect(section).toContain("ouro msg --to <agent> --session <your-name> --why \"<reason>\" \"<message>\"")
    expect(section).toContain("ouro sessions --agent <agent> --show <your-name>")
  })
})
