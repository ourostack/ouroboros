import * as fs from "node:fs"
import * as path from "node:path"
import { describe, expect, it } from "vitest"

import { MIND_COMMANDS } from "../../heart/daemon/cli-commands/mind"

// The flags of every `ouro-v2 run-turn` command in the README are checked against the v2 CLI by
// engine/crates/ouro-cli/tests/ouro-cli/cli.rs (readme_run_turn_commands_use_only_flags_run_turn_takes).
describe("reaching an agent from Orca", () => {
  it("names why Orca mail fails, the doors that reach the agent, and the code ouro msg answers with", () => {
    const readme = fs.readFileSync(path.resolve(process.cwd(), "README.md"), "utf-8")
    const start = readme.indexOf("### Reaching an agent from Orca or a script")
    expect(start).toBeGreaterThan(-1)
    const section = readme.slice(start, readme.indexOf("\n## ", start))

    expect(section).toContain("`orca orchestration send --to <agent>` fails with `terminal_not_found`")
    expect(section).toContain("ouro-v2 run-turn --bundle ~/AgentBundles/<agent>.ouro --session <your-name> --message \"<message>\"")
    expect(section).toContain("ouro msg --to <agent> --why \"<reason>\" \"<message>\"")
    expect(section).toContain("`runs-on-v2`")
    const msg = MIND_COMMANDS.find((command) => command.name === "msg")
    expect(msg?.ax.errors.map((card) => card.code)).toContain("runs-on-v2")
  })
})
