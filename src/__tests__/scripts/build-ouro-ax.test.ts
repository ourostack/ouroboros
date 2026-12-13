import { spawnSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it } from "vitest"
import { CLI_ENTRY_POINTS } from "../../heart/daemon/cli-manifest"

const REPO_ROOT = path.resolve(__dirname, "../../..")
const {
  OURO_AX_PROGRAMS,
  buildOuroAxPrograms,
  formatDiagnostics,
  renderLauncherSource,
  rewriteOuroAxSubpathImports,
  runBuildOuroAxCli,
} = require(path.join(REPO_ROOT, "scripts", "build-ouro-ax.cjs"))

const cleanupDirs: string[] = []

function makeTempDir(prefix: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  cleanupDirs.push(dir)
  return dir
}

function collectFiles(dir: string): string[] {
  const files: string[] = []
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const fullPath = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      files.push(...collectFiles(fullPath))
    } else if (entry.isFile()) {
      files.push(fullPath)
    }
  }
  return files
}

afterEach(() => {
  for (const dir of cleanupDirs.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("build-ouro-ax script", { timeout: 30_000 }, () => {
  it("rewrites #ouro-ax subpath imports and re-exports to relative paths without touching comments", () => {
    const input = [
      'export { runCli } from "#ouro-ax/cli.ts";',
      'import { AxError } from \'#ouro-ax/problem.ts\';',
      'const mod = await import("#ouro-ax/help.ts");',
      "// mentions #ouro-ax/cli.ts in a comment",
    ].join("\n")

    expect(rewriteOuroAxSubpathImports(input)).toBe([
      'export { runCli } from "./cli.ts";',
      'import { AxError } from \'./problem.ts\';',
      'const mod = await import("./help.ts");',
      "// mentions #ouro-ax/cli.ts in a comment",
    ].join("\n"))
  })

  it("renders CJS launchers with quietPipes and sync exports only where configured", () => {
    const syncSource = renderLauncherSource({ name: "flows", quietPipes: true }, ["defineSuite", "main"])
    expect(syncSource).toContain('Promise.all([import("./esm/flows.js"), import("./esm/flows.kit.mjs")])')
    expect(syncSource).toContain("kit.quietPipes(process)")
    expect(syncSource).toContain("exports.defineSuite = program.defineSuite")
    expect(syncSource).toContain('const program = require("./esm/flows.js")')

    const asyncSource = renderLauncherSource({ name: "surfaces", quietPipes: false }, [])
    expect(asyncSource).toContain('import("./esm/surfaces.js")')
    expect(asyncSource).not.toContain("quietPipes")
    expect(asyncSource).not.toContain("} else {")
  })

  it("reports stdout on CLI success and stderr with exit 1 on failure", () => {
    const stdout: string[] = []
    const stderr: string[] = []

    const okCode = runBuildOuroAxCli(["/repo"], {
      defaultRepoRoot: "/default",
      buildOuroAxPrograms: () => 3,
      resolve: path.resolve,
      writeStdout: (text: string) => stdout.push(text),
      writeStderr: (text: string) => stderr.push(text),
    })
    expect(okCode).toBe(0)
    expect(stdout.join("")).toBe("built 3 Ouro AX kit programs into dist/ouro-ax\n")
    expect(stderr).toEqual([])

    const failCode = runBuildOuroAxCli([], {
      defaultRepoRoot: "/default",
      buildOuroAxPrograms: () => {
        throw new Error("boom")
      },
      resolve: path.resolve,
      writeStdout: (text: string) => stdout.push(text),
      writeStderr: (text: string) => stderr.push(text),
    })
    expect(failCode).toBe(1)
    expect(stderr.join("")).toBe("boom\n")
  })

  it("formats diagnostics both with and without file locations", () => {
    const ts = require("typescript")
    const sourceFile = ts.createSourceFile(path.join(REPO_ROOT, "src/ouro-ax/sample.ts"), "const x = 1\n", ts.ScriptTarget.ES2022)
    const formatted = formatDiagnostics(ts, [
      { code: 1234, messageText: "global failure" },
      { code: 5678, messageText: "local failure", file: sourceFile, start: 6 },
    ], REPO_ROOT)

    expect(formatted).toContain("TS1234: global failure")
    expect(formatted).toContain("src/ouro-ax/sample.ts:1:7 - error TS5678: local failure")
  })

  it("builds every declared dist/ouro-ax/*.js entry point into standalone runnable programs without #ouro-ax imports", () => {
    const declaredAxPrograms = [...new Set(
      CLI_ENTRY_POINTS
        .map((entry) => entry.name.split(" ")[1])
        .filter((filePath): filePath is string => Boolean(filePath?.startsWith("dist/ouro-ax/"))),
    )].sort()

    expect(declaredAxPrograms).toEqual(
      OURO_AX_PROGRAMS.map((program: { name: string }) => `dist/ouro-ax/${program.name}.js`).sort(),
    )

    // Build into an isolated temp folder with no src/ and no parent #ouro-ax/* imports map, matching an npm install.
    const isolatedRoot = makeTempDir("ouro-ax-build-test-")
    const outDir = path.join(isolatedRoot, "dist", "ouro-ax")
    expect(buildOuroAxPrograms(REPO_ROOT, { outDir })).toBe(3)

    for (const relativePath of declaredAxPrograms) {
      expect(fs.existsSync(path.join(isolatedRoot, relativePath))).toBe(true)
    }
    expect(JSON.parse(fs.readFileSync(path.join(outDir, "esm", "package.json"), "utf8"))).toEqual({ type: "module" })
    expect(fs.existsSync(path.join(outDir, "package.json"))).toBe(false)

    // None of the built files may retain #ouro-ax/ specifiers pointing at src/.
    for (const file of collectFiles(outDir)) {
      if (!/\.(c|m)?js$/.test(file)) continue
      expect(fs.readFileSync(file, "utf8")).not.toContain("#ouro-ax/")
    }

    // CommonJS modules placed alongside the launchers (like dist/ouro-ax/help.js) still load via require().
    const cjsSibling = path.join(outDir, "help.js")
    fs.writeFileSync(cjsSibling, 'exports.marker = "cjs-ok"\n')
    const cjsCheck = spawnSync(process.execPath, ["-e", "process.stdout.write(require(process.argv[1]).marker)", cjsSibling], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(cjsCheck.status).toBe(0)
    expect(cjsCheck.stdout).toBe("cjs-ok")
    expect(cjsCheck.stderr).toBe("")

    // flows.js --help and help --json exit 0 with clean stderr.
    const flowsHelp = spawnSync(process.execPath, [path.join(outDir, "flows.js"), "--help"], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(flowsHelp.status).toBe(0)
    expect(flowsHelp.stdout).toContain("ax-flows")
    expect(flowsHelp.stderr).toBe("")

    const flowsHelpJson = spawnSync(process.execPath, [path.join(outDir, "flows.js"), "help", "--json"], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(flowsHelpJson.status).toBe(0)
    expect(JSON.parse(flowsHelpJson.stdout).tool).toBe("ax-flows")
    expect(flowsHelpJson.stderr).toBe("")

    // xray.js --help and claims --json exit 0 with clean stderr.
    const xrayHelp = spawnSync(process.execPath, [path.join(outDir, "xray.js"), "--help"], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(xrayHelp.status).toBe(0)
    expect(xrayHelp.stdout).toContain("ax-xray")
    expect(xrayHelp.stderr).toBe("")

    const xrayClaims = spawnSync(process.execPath, [path.join(outDir, "xray.js"), "claims", "--json"], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(xrayClaims.status).toBe(0)
    expect(Array.isArray(JSON.parse(xrayClaims.stdout).claims)).toBe(true)
    expect(xrayClaims.stderr).toBe("")

    // surfaces.js extract exits 0 on a fixture file, and surfaces.js --help exits 2 with its usage line.
    const fixtureFile = path.join(isolatedRoot, "sample.js")
    fs.writeFileSync(fixtureFile, "export const value = 1\n")
    const surfacesExtract = spawnSync(process.execPath, [path.join(outDir, "surfaces.js"), "extract", fixtureFile, "--tool", "demo"], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(surfacesExtract.status).toBe(0)
    expect(JSON.parse(surfacesExtract.stdout)).toMatchObject({ ax: "surfaces/1", tool: "demo" })
    expect(surfacesExtract.stderr).toBe("")

    const surfacesUsage = spawnSync(process.execPath, [path.join(outDir, "surfaces.js"), "--help"], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(surfacesUsage.status).toBe(2)
    expect(surfacesUsage.stderr).toContain("surfaces: --help: is not a command.")
    expect(surfacesUsage.stderr).not.toContain("MODULE_TYPELESS_PACKAGE_JSON")

    // A flow suite module can import defineSuite/defineFlow/inProcess directly from dist/ouro-ax/flows.js.
    const suitePath = path.join(isolatedRoot, "suite.mjs")
    const reportDir = path.join(isolatedRoot, "flow-report")
    fs.writeFileSync(suitePath, [
      `import { defineSuite, defineFlow, inProcess } from ${JSON.stringify(path.join(outDir, "flows.js"))};`,
      "export default defineSuite({",
      '  tool: "demo",',
      '  cli: inProcess((argv, io) => { io.stdout.write(argv.join(" ") + "\\n"); return 0; }),',
      "  start: async () => ({ env: {}, stop: async () => {} }),",
      "  guard: async () => true,",
      '  flows: [defineFlow({ id: "ping", rubric: "predictable", goal: "echo ok", steps: [{ id: "s1", run: ["ok"], expect: { exit: 0, text: { has: ["ok"] } } }] })],',
      "});",
    ].join("\n"))
    const flowsRun = spawnSync(process.execPath, [path.join(outDir, "flows.js"), "run", suitePath, "--out", reportDir], {
      cwd: isolatedRoot,
      encoding: "utf8",
    })
    expect(flowsRun.status).toBe(0)
    expect(flowsRun.stdout).toContain("pass  ping")
    expect(flowsRun.stderr).toBe("")
  })

  it("fails fast with TypeScript diagnostics when an Ouro AX source fails typechecking", () => {
    const brokenRoot = makeTempDir("ouro-ax-broken-test-")
    const brokenSrc = path.join(brokenRoot, "src", "ouro-ax")
    fs.mkdirSync(brokenSrc, { recursive: true })
    fs.writeFileSync(path.join(brokenSrc, "flows.ts"), "export const bad: number = 'oops'\n")
    fs.writeFileSync(path.join(brokenSrc, "surfaces.ts"), "export const ok = 1\n")
    fs.writeFileSync(path.join(brokenSrc, "xray.ts"), "export const ok = 2\n")

    expect(() => buildOuroAxPrograms(brokenRoot)).toThrow(/Ouro AX build failed:[\s\S]*TS2322/)
  })
})
