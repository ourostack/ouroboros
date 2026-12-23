import { spawnSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"

import { describe, expect, it } from "vitest"

const root = path.resolve(__dirname, "../../..")

function install({ headers }: { headers: boolean }) {
  const node = fs.mkdtempSync(path.join(os.tmpdir(), "ci-install-"))
  fs.mkdirSync(path.join(node, "bin"))
  fs.writeFileSync(path.join(node, "bin/node"), "#!/bin/sh\n", { mode: 0o755 })
  fs.writeFileSync(path.join(node, "bin/npm"), '#!/bin/sh\necho "npm $*"\n', { mode: 0o755 })
  if (headers) {
    fs.mkdirSync(path.join(node, "include/node"), { recursive: true })
    fs.writeFileSync(path.join(node, "include/node/node.h"), "")
  }
  const result = spawnSync("bash", [path.join(root, "scripts/ci-install.sh"), "--no-audit"], { env: { PATH: `${node}/bin:/usr/bin:/bin` }, encoding: "utf8" })
  fs.rmSync(node, { recursive: true, force: true })
  return { ...result, node }
}

describe("CI's dependency install", () => {
  it("builds native packages with the headers beside Node, and stops when they are missing instead of downloading them", () => {
    const good = install({ headers: true })
    expect(good.stdout.trim()).toBe(`npm ci --nodedir=${good.node} --no-audit`)
    expect(good.status).toBe(0)
    const missing = install({ headers: false })
    expect(missing.status).toBe(1)
    expect(missing.stdout).toContain("::error::no Node headers")
    expect(missing.stdout).not.toContain("npm ci")
  })

  it("is how every workflow installs, so none downloads Node's headers", () => {
    const dir = path.join(root, ".github/workflows")
    const plain = fs.readdirSync(dir).filter((file) => /^\s*(run: )?npm ci\s*$/m.test(fs.readFileSync(path.join(dir, file), "utf8")))
    expect(plain).toEqual([])
  })

  it("comes from the commit under test in a job that checks out an older one, which may not have the script", () => {
    const dir = path.join(root, ".github/workflows")
    const jobs = fs.readdirSync(dir).flatMap((file) => fs.readFileSync(path.join(dir, file), "utf8").split(/^(?= {2}[\w-]+:$)/m))
    const older = jobs.filter((job) => /git checkout --detach/.test(job) && job.includes("ci-install.sh"))
    expect(older).toHaveLength(1)
    expect(older[0]).toContain('git show "$GITHUB_SHA:scripts/ci-install.sh"')
    expect(older[0]).not.toContain("bash scripts/ci-install.sh")
  })
})
