import * as path from "path"
import { spawnSync } from "child_process"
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

  it("names the card and what is wrong with its text, and leaves the effect to CI", () => {
    expect(weakCards({})).toEqual([])
    expect(weakCards({ when: "word ".repeat(50) })[0]).toMatch(/^src\/demo\.ts cli:demo run: when: .*200 characters/)
    expect(weakCards({ when: "Run the demo" })[0]).toContain("fewer than 3 words")
    expect(weakCards({ errors: [{ code: "demo-missing", means: "One line.\nAnd another.", fix: "Pick another folder." }] })[0]).toMatch(/errors\[0\].*means/)
  }, 60_000)
})
