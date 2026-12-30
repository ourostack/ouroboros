import * as path from "path"
import { spawnSync } from "child_process"
import { mkdtempSync, rmSync } from "fs"
import { tmpdir } from "os"
import { pathToFileURL } from "url"
import { describe, expect, it } from "vitest"

const root = path.resolve(__dirname, "../../..")
const script = path.join(root, "scripts/check-cards.cjs")

function weakCards(card: Record<string, unknown>): string[] {
  const door = { id: "cli:demo run", kind: "cli", product: "harness", name: "demo run", description: "Run the demo.", file: "src/demo.ts", line: 1, evidence: {}, card: {
    id: "cli:demo run", group: "lifecycle", effect: "read",
    when: "Pick this to see a made-up command answer with invented numbers.",
    errors: [{ code: "demo-missing", means: "There is no demo here.", fix: "Pick another folder." }],
    ...card,
  } }
  const code = `require(${JSON.stringify(script)}).weakCards(${JSON.stringify(root)}, [${JSON.stringify(door)}]).then((lines) => console.log(JSON.stringify(lines)))`
  const ran = spawnSync(process.execPath, ["-e", code], { encoding: "utf8" })
  if (ran.status !== 0) throw new Error(ran.stderr)
  return JSON.parse(ran.stdout) as string[]
}

describe("npm run check:cards", () => {
  it("finds the cards of the CLI, the MCP server and the in-turn tools, and passes on what is here", () => {
    const ran = spawnSync(process.execPath, [script], { cwd: root, encoding: "utf8" })
    expect(ran.stderr).toBe("")
    expect(ran.status).toBe(0)
    // Hundreds, so a loader that lost a whole kind of door would show.
    expect(Number(/^(\d+) cards checked, 0 to fix$/m.exec(ran.stdout)?.[1])).toBeGreaterThan(400)
  }, 120_000)

  it("finds an engine tool's card filed under a name that isn't its tool's", () => {
    // No tool's name, a tool whose card is in a list as speak's is, a tool whose definition carries its card, and a generated tool.
    const code = `
      const { cardedDoors, loadTypeScript, weakCards } = require(${JSON.stringify(script)})
      const root = ${JSON.stringify(root)}
      loadTypeScript(root)
      const speak = require(root + "/src/repertoire/tools-flow.ts").toolCards.find((card) => card.id === "tool:speak")
      const misnamed = async (name) => { speak.id = "tool:" + name; return weakCards(root, cardedDoors(root)) }
      ;(async () => { console.log("\\n" + JSON.stringify([await misnamed("lighthouse"), await misnamed("settle"), await misnamed("shell"), await misnamed("mailbox_send")])) })()`
    const home = mkdtempSync(path.join(tmpdir(), "check-cards-test-"))
    const guard = pathToFileURL(path.join(root, "scripts/ouro-census/guard.mjs")).href
    const ran = spawnSync(process.execPath, ["--import", guard, "-e", code], { encoding: "utf8", env: { ...process.env, HOME: home } })
    rmSync(home, { recursive: true, force: true })
    expect(ran.status, ran.stderr).toBe(0)
    const file = "src/repertoire/tools-flow.ts"
    expect(JSON.parse(ran.stdout.trim().split("\n").at(-1)!)).toEqual([
      [`${file} tool:lighthouse: id: no tool is named lighthouse`],
      [`${file} tool:settle: id: settle has another card too`],
      [`${file} tool:shell: id: shell has another card too`],
      [`${file} tool:mailbox_send: id: mailbox_send has another card too`],
    ])
  }, 120_000)

  it("names the card and what is wrong with its text, and leaves the effect to CI", () => {
    expect(weakCards({})).toEqual([])
    expect(weakCards({ when: "word ".repeat(50) })[0]).toMatch(/^src\/demo\.ts cli:demo run: when: .*200 characters/)
    expect(weakCards({ when: "Run the demo" })[0]).toContain("fewer than 3 words")
    expect(weakCards({ errors: [{ code: "demo-missing", means: "One line.\nAnd another.", fix: "Pick another folder." }] })[0]).toMatch(/errors\[0\].*means/)
  }, 60_000)
})
