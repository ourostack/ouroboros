import { beforeAll, describe, expect, it } from "vitest"
import { spawnSync } from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { SANCTUARY_GIT_EXCLUDES } from "../../../heart/daemon/sanctuary-bundle-migration"

// The cutover runs its PRINT_EXCLUDE_SCRIPT with node in the shipped image, `docker run --network none --entrypoint node <image> -e <script>`.
const IMAGE_MODULE = "/opt/ouro/dist/heart/daemon/sanctuary-bundle-migration.js"
const BUILT_MODULE = path.resolve("dist/heart/daemon/sanctuary-bundle-migration.js")
// The compiled files this command runs through; a stale or missing one means the test compiles first.
const COMMAND_SOURCES = ["sanctuary-bundle-migration"]

function builtIsCurrent(): boolean {
  return COMMAND_SOURCES.every((name) => {
    const built = path.resolve("dist/heart/daemon", `${name}.js`)
    const source = path.resolve("src/heart/daemon", `${name}.ts`)
    return fs.existsSync(built) && fs.statSync(built).mtimeMs >= fs.statSync(source).mtimeMs
  })
}

describe("the cutover's exclude list", () => {
  beforeAll(() => {
    if (builtIsCurrent()) return
    // The TypeScript step of the repo's build (scripts/build.cjs), which writes dist/ as the image copies it.
    const build = spawnSync(process.execPath, [require.resolve("typescript/bin/tsc"), "-p", "."], { encoding: "utf8" })
    if (build.status !== 0) throw new Error(`tsc failed: ${build.stdout}${build.stderr}`)
  }, 300_000)

  it("the cutover's script prints exactly SANCTUARY_GIT_EXCLUDES, one per line, and exits 0", () => {
    const dockerfile = fs.readFileSync("deploy/unraid/Dockerfile", "utf8")
    expect(dockerfile).toContain("WORKDIR /opt/ouro")
    expect(dockerfile).toContain("COPY dist ./dist")
    expect(path.relative("/opt/ouro", IMAGE_MODULE)).toBe(path.relative(process.cwd(), BUILT_MODULE))
    const script = /^PRINT_EXCLUDE_SCRIPT='(.*)'$/mu.exec(fs.readFileSync("deploy/unraid/sanctuary-sync-cutover.sh", "utf8"))![1]!
    expect(script).toContain(IMAGE_MODULE)

    const home = fs.mkdtempSync(path.join(os.tmpdir(), "git-exclude-cli-"))
    try {
      const run = spawnSync(process.execPath, ["-e", script.replace(IMAGE_MODULE, BUILT_MODULE)], {
        encoding: "utf8",
        env: { PATH: process.env.PATH, HOME: home },
        timeout: 60_000,
      })
      expect(run.stderr).toBe("")
      expect(run.status).toBe(0)
      expect(run.stdout).toBe(`${SANCTUARY_GIT_EXCLUDES.join("\n")}\n`)
      expect(run.stdout.trimEnd().split("\n")).toEqual([...SANCTUARY_GIT_EXCLUDES])
    } finally {
      fs.rmSync(home, { recursive: true, force: true })
    }
  }, 60_000)
})
