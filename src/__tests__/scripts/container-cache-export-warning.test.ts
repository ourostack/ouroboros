import { spawn, spawnSync } from "node:child_process"
import { createHash } from "node:crypto"
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { createServer } from "node:http"
import type { AddressInfo } from "node:net"
import { tmpdir } from "node:os"
import { join } from "node:path"

import { afterEach, describe, expect, it } from "vitest"

const scriptPath = join(process.cwd(), "scripts/container-cache-export-warning.sh")
const tempDirs: string[] = []

afterEach(() => {
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true })
})

function warn(log: string) {
  const dir = mkdtempSync(join(tmpdir(), "cache-warning-"))
  tempDirs.push(dir)
  const logPath = join(dir, "build.log")
  writeFileSync(logPath, log)
  return spawnSync(scriptPath, [logPath], { encoding: "utf8" })
}

// Shaped like run 44578021381, where the image push finished (#33) and only the cache export (#35) failed.
const cacheExportFailure = `#33 exporting to image
#33 pushing manifest for ghcr.io/ourostack/ouroboros-butler 4.6s done
#33 DONE 29.9s

#35 exporting to GitHub Actions Cache
#35 sending cache export 17.4s done
#35 ERROR: internal
`

describe("container cache export warning", () => {
  it("warns, without failing, when only the GitHub Actions cache export errored", () => {
    const result = warn(cacheExportFailure)

    expect(result.status).toBe(0)
    expect(result.stdout).toContain("::warning::The GitHub Actions build cache export failed (ERROR: internal)")
  })

  it("stays silent when the cache export succeeded", () => {
    const result = warn("#35 exporting to GitHub Actions Cache\n#35 sending cache export 3.1s done\n#35 DONE 3.4s\n")

    expect(result.status).toBe(0)
    expect(result.stdout).toBe("")
  })

  it("does not report a failure of another build step as a cache export failure", () => {
    const result = warn("#33 exporting to image\n#33 pushing manifest\n#33 ERROR: denied: permission_denied\n#35 exporting to GitHub Actions Cache\n#35 DONE 1s\n")

    expect(result.status).toBe(0)
    expect(result.stdout).toBe("")
  })
})

describe("container publish cache boundary", () => {
  const workflow = readFileSync(".github/workflows/container-publish.yml", "utf8")

  it("ignores only the cache export error and keeps every build attempt otherwise fatal", () => {
    expect(workflow.match(/cache-to: .*ignore-error=true/gu)).toHaveLength(1)
    expect(workflow.split("\n").filter((line) => !line.trim().startsWith("#") && line.includes("ignore-error"))).toHaveLength(1)
    const lastAttempt = workflow.slice(workflow.indexOf("(attempt 3 of 3)\n        if: steps.retry-3.outcome"))
    expect(lastAttempt.slice(0, lastAttempt.indexOf("uses: docker/build-push-action@v6"))).not.toContain("continue-on-error")
    expect(workflow).toContain("scripts/container-cache-export-warning.sh")
  })

  it("bounds the BuildKit Actions cache to mode=min and exports once per Dockerfile scope", () => {
    const cacheToLines = workflow
      .split("\n")
      .filter((line) => !line.trim().startsWith("#") && /^\s*cache-to:/u.test(line))
    expect(cacheToLines).toHaveLength(1)
    expect(cacheToLines[0]).toContain("mode=min")
    expect(cacheToLines[0]).not.toContain("mode=max")
    expect(cacheToLines[0]).toContain("steps.build-cache.outputs.export == 'true'")
    expect(workflow).toContain("cache-from: type=gha,scope=${{ steps.build-cache.outputs.scope }}")
    expect(workflow).toContain('readFileSync("deploy/unraid/Dockerfile")')
    const buildJob = workflow.slice(workflow.indexOf("\n  build:\n"), workflow.indexOf("\n  publish:\n"))
    expect(buildJob).toContain("actions: read")
  })

  it.each([
    { name: "exports when no index exists for the Dockerfile scope", indexCount: 0, blobCount: 0, status: 200, expectedExport: "true", expectWarning: false },
    { name: "skips export when both the scope index and blobs already exist", indexCount: 1, blobCount: 12, status: 200, expectedExport: "false", expectWarning: false },
    { name: "exports when the scope index exists but no blobs remain", indexCount: 1, blobCount: 0, status: 200, expectedExport: "true", expectWarning: false },
    { name: "warns and skips export without failing when the cache API errors", indexCount: 0, blobCount: 0, status: 500, expectedExport: "false", expectWarning: true },
  ])("plans build cache export: $name", async ({ indexCount, blobCount, status, expectedExport, expectWarning }) => {
    const match = workflow.match(/- name: Plan build cache export[\s\S]*?run: \|\n((?: {10}.*\n)+)/u)
    expect(match).not.toBeNull()
    const runScript = match![1].replace(/^ {10}/gmu, "")
    const expectedHash = createHash("sha256").update(readFileSync("deploy/unraid/Dockerfile")).digest("hex").slice(0, 12)
    const expectedScope = `butler-amd64-${expectedHash}`
    const requestedKeys: string[] = []

    const server = createServer((req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1")
      const key = url.searchParams.get("key") ?? ""
      requestedKeys.push(key)
      if (status !== 200) {
        res.writeHead(status, { "Content-Type": "application/json" })
        res.end(JSON.stringify({ message: "error" }))
        return
      }
      const totalCount = key === `index-${expectedScope}-` ? indexCount : key === "buildkit-blob-" ? blobCount : -1
      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(JSON.stringify({ total_count: totalCount }))
    })
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
    const { port } = server.address() as AddressInfo

    const dir = mkdtempSync(join(tmpdir(), "cache-plan-"))
    tempDirs.push(dir)
    const outputPath = join(dir, "github-output")
    writeFileSync(outputPath, "")

    try {
      const result = await new Promise<{ code: number | null; stdout: string; stderr: string }>((resolve, reject) => {
        const child = spawn("bash", ["-euo", "pipefail", "-c", runScript], {
          env: {
            ...process.env,
            ARCH: "amd64",
            GH_TOKEN: "test-token",
            GITHUB_API_URL: `http://127.0.0.1:${port}`,
            GITHUB_REPOSITORY: "ourostack/ouroboros",
            GITHUB_OUTPUT: outputPath,
          },
        })
        let stdout = ""
        let stderr = ""
        child.stdout.on("data", (chunk: Buffer) => { stdout += chunk.toString("utf8") })
        child.stderr.on("data", (chunk: Buffer) => { stderr += chunk.toString("utf8") })
        child.on("error", reject)
        child.on("close", (code) => resolve({ code, stdout, stderr }))
      })

      expect(result.code).toBe(0)
      expect(result.stderr).toBe("")
      expect(readFileSync(outputPath, "utf8")).toBe(`scope=${expectedScope}\nexport=${expectedExport}\n`)
      expect(requestedKeys.sort()).toEqual(["buildkit-blob-", `index-${expectedScope}-`])
      if (expectWarning) {
        expect(result.stdout).toContain("::warning::Could not query Actions caches")
      } else {
        expect(result.stdout).toBe("")
      }
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()))
    }
  })
})
