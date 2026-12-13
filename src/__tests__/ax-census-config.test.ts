import { readFileSync } from "fs"
import { join, relative, resolve } from "path"
import { describe, expect, it } from "vitest"
import { sourceFiles } from "../../scripts/ouro-census/walkers/source-files.mts"

const root = resolve(__dirname, "../..")

interface WalkerSource {
  walker: string
  source: string
  skip?: string[]
}

const config = JSON.parse(readFileSync(join(root, "ax/census.config.json"), "utf8")) as { sources: WalkerSource[] }

// src/ouro-ax is the Ouro AX kit, vendored from ouro-ui, and the build leaves most of it out. The tool-schemas walker
// loads the built module of each file that looks like it holds tools, so a kit file the build skips stops the census:
// Ouro UI v1.3.1063's example CLI calls feedbackCommand({ tool: ... }), and the census failed with
// "dist/ouro-ax/example-cli.js is missing". The kit's doors are ouro-ui's to count. The census accepts the skip only
// while every file in the folder is pinned in upstream-sources.lock.json.
describe("AX census config", () => {
  const toolSchemas = config.sources.find((source) => source.walker === "tool-schemas")

  it("skips the vendored Ouro AX kit in the tool-schemas walker, and the census accepts the skip", () => {
    expect(toolSchemas).toBeDefined()
    expect(toolSchemas!.skip ?? []).toContain("src/ouro-ax")
    const listed = sourceFiles({ root, source: toolSchemas!.source, skip: toolSchemas!.skip }, "tool-schemas", /\.[cm]?tsx?$/, /\.d\.[cm]?ts$/)
    const walked = listed.files.map((file) => relative(root, file))

    expect(listed.errors).toEqual([])
    expect(listed.excluded).toContainEqual({ hit: "src/ouro-ax", category: "vendored" })
    expect(walked.filter((file) => file.startsWith("src/ouro-ax/"))).toEqual([])
    // The skip leaves the harness's own tools in the walk.
    expect(walked).toContain("src/repertoire/tools.ts")
  })
})
