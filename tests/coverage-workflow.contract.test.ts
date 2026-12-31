import { readdirSync, readFileSync } from "fs"
import { join } from "path"
import { runInNewContext } from "vm"

import { describe, expect, it } from "vitest"

describe("coverage workflow contract", () => {
  it("uploads run artifacts from the temp-run root and tolerates fast-fail skips", () => {
    const workflow = readFileSync(
      join(process.cwd(), ".github", "workflows", "coverage.yml"),
      "utf8",
    )

    expect(workflow).toContain("Resolve Coverage Artifact Root")
    expect(workflow).toContain("join(tmpdir(), 'ouroboros-test-runs', 'ouroboros-agent-harness')")
    expect(workflow).toContain("path: ${{ env.COVERAGE_ARTIFACT_ROOT }}")
    expect(workflow).toContain("if-no-files-found: ignore")
    expect(workflow).not.toContain("${{ env.HOME }}/.agentstate/test-runs/ouroboros-agent-harness")
  })

  it("gives merge queue builds and pushes to main a runner line that no pull request joins", () => {
    const folder = join(process.cwd(), ".github", "workflows")
    const jobsIn = (file: string) =>
      readFileSync(join(folder, file), "utf8")
        .split("\njobs:\n")[1]
        .split(/^(?=  [a-zA-Z_][\w-]*:\n)/m)
        .filter((job) => /^  \S+:\n/.test(job))
        .map((job) => ({ name: `${file} ${job.trim().split(":")[0]}`, job }))
    const everyJob = readdirSync(folder).filter((file) => file.endsWith(".yml")).flatMap(jobsIn)
    const queueAndMain = `runs-on: \${{ contains(fromJSON('["merge_group", "push"]'), github.event_name) && 'ubuntu-26.04' || 'ubuntu-latest' }}\n`
    const onlyOnPush = /^    if: github\.event_name == 'push'(?!.*\|\|)/m

    const pullRequestsInTheLine = everyJob
      .filter(({ job }) => !onlyOnPush.test(job))
      .filter(({ job }) => job
        .replace(queueAndMain, "")
        .replace(/github\.event_name == 'merge_group' && [^|\n]*\|\|/, "")
        .includes("ubuntu-26.04"))
    expect(pullRequestsInTheLine.map(({ name }) => name)).toEqual([])

    const outsideTheLine = ["coverage.yml", "ax-xray.yml", "rust-v2-sim.yml", "v2-plugins.yml"]
      .flatMap(jobsIn)
      .filter(({ job }) => !job.includes(onlyOnPush.test(job) ? "runs-on: ubuntu-26.04\n" : queueAndMain))
    expect(outsideTheLine.map(({ name }) => name)).toEqual([
      "coverage.yml integration-windows-friends", // needs Windows
      "coverage.yml integration-eval-sandbox", // needs ubuntu-24.04
      "coverage.yml trust-canary", // runs only on the schedule
    ])
  })

  it("starts the coverage shards as soon as it's known that they're needed", () => {
    const workflow = readFileSync(
      join(process.cwd(), ".github", "workflows", "coverage.yml"),
      "utf8",
    )
    const shardJob = workflow.split("\n  coverage-shard:\n")[1].split("\n    steps:")[0]

    expect(shardJob).toContain("    needs: changes\n")
  })

  it("passes a required check without a machine only when nothing it stands for failed or was left out by mistake", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const runs = (job: string, typescript: string | undefined, results: Record<string, string>): boolean => {
      const body = workflow.split(`\n  ${job}:\n`)[1].split("\n    steps:")[0]
      const condition = body.split("\n    if: >-\n")[1].split("\n    runs-on:")[0].replace(/needs\.([\w-]+)/g, 'needs["$1"]')
      const listed = [...body.split("    needs:\n")[1].split("    if:")[0].matchAll(/^ {6}- (\S+)$/gm)].map((match) => match[1])
      const needs = Object.fromEntries(listed.map((name) => [name, { result: results[name] ?? "success", outputs: { typescript } }]))
      return runInNewContext(condition, { needs, cancelled: () => false, github: { event_name: "merge_group" } })
    }
    const lanes = { coverage: ["coverage-shard"], integration: ["integration-hermetic", "integration-windows-friends", "integration-eval-sandbox"], "package-e2e": ["package-e2e-npm"] }

    for (const [job, tests] of Object.entries(lanes)) {
      const all = (result: string) => Object.fromEntries(tests.map((name) => [name, result]))
      // Nothing it reads changed, so its tests were skipped.
      expect(runs(job, "false", all("skipped"))).toBe(false)
      // `coverage` still has the shards' results to put together. The others have nothing left to do.
      expect(runs(job, "true", all("success"))).toBe(job === "coverage")
      for (const name of tests) for (const result of ["failure", "cancelled", "skipped"]) expect(runs(job, "true", { [name]: result })).toBe(true)
      // Nobody could say what changed, so the tests were skipped too.
      expect(runs(job, undefined, { changes: "failure", ...all("skipped") })).toBe(true)
    }
    for (const name of ["prepass", "static-checks"]) expect(runs("coverage", "false", { "coverage-shard": "skipped", [name]: "failure" })).toBe(true)
  })

  it("leaves out of every job it can skip the files whose change skips it", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const skipped = workflow.split(/^(?=  [\w-]+:\n)/m).filter((job) => job.includes("if: needs.changes.outputs.typescript == 'true'\n"))

    expect(skipped.map((job) => job.trim().split(":")[0])).toEqual(["coverage-shard", "integration-hermetic", "integration-windows-friends", "integration-eval-sandbox", "package-e2e-npm"])
    for (const job of skipped) expect(job).toMatch(/^ {6}- [&*]leave-out\n/m)
  })

  it("uses the current Node 24-compatible GitHub action majors", () => {
    const workflow = readFileSync(
      join(process.cwd(), ".github", "workflows", "coverage.yml"),
      "utf8",
    )

    expect(workflow).toContain("uses: actions/checkout@v6")
    expect(workflow).toContain("uses: actions/setup-node@v6")
    expect(workflow).toContain("uses: actions/upload-artifact@v7")
    expect(workflow).not.toContain("uses: actions/checkout@v4")
    expect(workflow).not.toContain("uses: actions/setup-node@v4")
    expect(workflow).not.toContain("uses: actions/upload-artifact@v4")
  })

  // The release paths moved to scripts/release-paths.cjs, shared by the preflight and the release job on main.
  it("releases for releasable src changes, not src test-only churn", () => {
    const script = readFileSync(
      join(process.cwd(), "scripts", "release-paths.cjs"),
      "utf8",
    )

    expect(script).toContain('file.startsWith("skills/")')
    expect(script).toContain('(file.startsWith("src/") && !file.startsWith("src/__tests__/"))')
  })

  it("runs the shared release preflight before coverage on pull requests", () => {
    const workflow = readFileSync(
      join(process.cwd(), ".github", "workflows", "coverage.yml"),
      "utf8",
    )
    const packageJson = readFileSync(
      join(process.cwd(), "package.json"),
      "utf8",
    )

    expect(workflow).toContain("Release preflight (PRs only)")
    expect(workflow).toContain('npm run release:preflight -- --base-ref "origin/${{ github.base_ref }}"')
    expect(packageJson).toContain('"release:preflight": "node scripts/release-preflight.cjs"')
  })

  it("releases for packaged skill changes, and says when a change publishes nothing", () => {
    const paths = readFileSync(
      join(process.cwd(), "scripts", "release-paths.cjs"),
      "utf8",
    )
    const preflight = readFileSync(
      join(process.cwd(), "scripts", "release-preflight.cjs"),
      "utf8",
    )

    expect(paths).toContain('file.startsWith("skills/")')
    expect(preflight).toContain("no releasable changes: landing this publishes no new version")
  })

  it("publishes with the registry-safe npm channel selected before publish", () => {
    const workflow = readFileSync(
      join(process.cwd(), ".github", "workflows", "coverage.yml"),
      "utf8",
    )
    const tagPolicy = readFileSync(
      join(process.cwd(), "scripts", "npm-dist-tag-policy.cjs"),
      "utf8",
    )

    expect(workflow).toContain("Resolve @ouro.bot/cli publish tag")
    expect(workflow).toContain("Resolve ouro.bot wrapper publish tag")
    expect(workflow).toContain('node scripts/npm-dist-tag-policy.cjs publish-tag "@ouro.bot/cli"')
    expect(workflow).toContain('node scripts/npm-dist-tag-policy.cjs publish-tag "ouro.bot"')
    expect(tagPolicy).toContain("could not read npm dist-tags")
    expect(tagPolicy).toContain("latest dist-tag points at stable")
    expect(tagPolicy).not.toContain("repair-latest-if-prerelease")
    expect(workflow).toContain("id-token: write")
    expect(workflow).toContain("contents: read")
    expect(workflow).toContain("node-version: 24")
    expect(workflow).toContain("package-manager-cache: false")
    expect(workflow).toContain("trusted publishing requires npm >=11.5.1 on Node >=22.14")
    expect(workflow).toContain('node scripts/npm-publish-idempotency.cjs publish "${{ steps.cli-publish-tag.outputs.tag }}"')
    expect(workflow).toContain('node ../../scripts/npm-publish-idempotency.cjs publish "${{ steps.wrapper-publish-tag.outputs.tag }}"')
    expect(workflow).toContain("lookupPublishedVersion(`ouro.bot@${localVersion}`)")
    expect(workflow).not.toContain("--provenance")
    expect(workflow).not.toContain("npm dist-tag add")
    expect(workflow).toContain('scripts/npm-verify-exact-version.sh "@ouro.bot/cli" "$LOCAL"')
    expect(workflow).toContain('scripts/npm-verify-exact-version.sh "ouro.bot" "$LOCAL"')
  })

  it("keeps npm trusted-publishing package repository metadata exact", () => {
    const cliPackage = JSON.parse(
      readFileSync(join(process.cwd(), "package.json"), "utf8"),
    )
    const wrapperPackage = JSON.parse(
      readFileSync(join(process.cwd(), "packages", "ouro.bot", "package.json"), "utf8"),
    )

    expect(cliPackage.repository).toEqual({
      type: "git",
      url: "git+https://github.com/ourostack/ouroboros.git",
    })
    expect(wrapperPackage.repository).toEqual({
      type: "git",
      url: "git+https://github.com/ourostack/ouroboros.git",
    })
  })

  it("runs no workspace package install, typecheck or tests in either coverage gate", () => {
    for (const gatePath of [["scripts", "run-coverage-gate.cjs"], [".github", "scripts", "coverage-gate-sharded.cjs"]]) {
      const gate = readFileSync(join(process.cwd(), ...gatePath), "utf8")
      expect(gate).not.toContain('"--prefix"')
      expect(gate).not.toContain("_typecheck")
    }
  })
})
