import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "fs"
import { tmpdir } from "os"
import { dirname, join, relative, resolve } from "path"
import { describe, expect, it } from "vitest"
import { sourceFiles } from "../../scripts/ouro-census/walkers/source-files.mts"
import { walkToolSchemas } from "../../scripts/ouro-census/walkers/tool-schemas.mts"

const root = resolve(__dirname, "../..")

interface WalkerSource {
  walker: string
  source: string
  skip?: string[]
  passthrough?: string[]
}

const config = JSON.parse(readFileSync(join(root, "ax/census.config.json"), "utf8")) as { sources: WalkerSource[] }

describe("AX census config", () => {
  const toolSchemas = config.sources.find((source) => source.walker === "tool-schemas")

  // src/ouro-ax is the Ouro AX kit, vendored from ouro-ui, and the build leaves most of it out. The tool-schemas walker
  // loads the built module of each file that looks like it holds tools, so a kit file the build skips stops the census:
  // Ouro UI v1.3.1063's example CLI calls feedbackCommand({ tool: ... }), and the census failed with
  // "dist/ouro-ax/example-cli.js is missing". The kit's doors are ouro-ui's to count. The census accepts the skip only
  // while every file in the folder is pinned in upstream-sources.lock.json.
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

  // The census leaves a passthrough's schema out of the count, so a harness tool list sent through it would be a door
  // nobody counts (#1825). The config declares, after the function, the names every real call's arguments trace back
  // to, and the census reports any other call as a gap. This walks a small tree with the config's own passthrough.
  it("reports a harness tool list mapped through the MCP passthrough as a gap", async () => {
    const spec = toolSchemas?.passthrough?.find((p) => p.startsWith("src/repertoire/mcp-tools.ts#mcpToolSchema#"))
    expect(spec).toBeDefined()
    const fixture = mkdtempSync(join(tmpdir(), "census-passthrough-"))
    const write = (file: string, lines: string[]): void => {
      mkdirSync(dirname(join(fixture, file)), { recursive: true })
      writeFileSync(join(fixture, file), `${lines.join("\n")}\n`)
    }
    try {
      write("package.json", ["{}"])
      write("src/repertoire/mcp-tools.ts", [
        "export function mcpToolSchema(entry: { server: string; pluginId?: string }, tool: { name: string; description?: string; inputSchema?: object }) {",
        "  return {",
        "    type: \"function\" as const,",
        "    function: {",
        "      name: entry.pluginId ? `mcp__${entry.server}__${tool.name}` : `${entry.server}_${tool.name}`,",
        "      description: tool.description ?? \"\",",
        "      parameters: tool.inputSchema ?? {},",
        "    },",
        "  }",
        "}",
      ])
      write("dist/repertoire/mcp-tools.js", ["exports.mcpToolSchema = () => null"])
      // A connected server's tools, listed the way src/repertoire/mcp-tools.ts lists them.
      write("src/servers.ts", [
        "import { mcpToolSchema } from \"./repertoire/mcp-tools\"",
        "export function mcpToolsAsDefinitions(view: { entries: { server: string; tools: { name: string }[] }[] }) {",
        "  return view.entries.flatMap((entry) => entry.tools.map((tool) => mcpToolSchema(entry, tool)))",
        "}",
      ])
      // The harness's own tools, sent through the passthrough.
      write("src/harness.ts", [
        "import { mcpToolSchema } from \"./repertoire/mcp-tools\"",
        "export function harnessToolSchemas(harnessTools: { name: string }[]) {",
        "  return harnessTools.map((tool) => mcpToolSchema({ server: tool.name }, tool))",
        "}",
      ])
      const walk = (passthrough: string) => walkToolSchemas({ product: "harness", module: "dist", source: "src", root: fixture, passthrough: [passthrough] })

      const declared = await walk(spec!)
      expect(declared.errors).toEqual([])
      expect((declared.unwalked ?? []).map((gap) => `${gap.file}:${gap.line}`)).toEqual(["src/harness.ts:3"])

      // The passthrough without its sources, as the config had it before #1825, counts the same tree as clean.
      const bare = await walk(spec!.split("#").slice(0, 2).join("#"))
      expect(bare.errors).toEqual([])
      expect(bare.unwalked ?? []).toEqual([])
    } finally {
      rmSync(fixture, { recursive: true, force: true })
    }
  })
})
