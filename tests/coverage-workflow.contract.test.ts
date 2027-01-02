import { execFileSync, spawnSync } from "child_process"
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "fs"
import { tmpdir } from "os"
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
        // `coverage` leaves the line only to report a failure.
        .map((job) => job.replace("contains(needs.*.result, 'failure') && 'ubuntu-24.04-arm' || ", ""))
        .map((job) => ({ name: `${file} ${job.trim().split(":")[0]}`, job }))
    const everyJob = readdirSync(folder).filter((file) => file.endsWith(".yml")).flatMap(jobsIn)
    const queueAndMain = `runs-on: \${{ contains(fromJSON('["merge_group", "push"]'), github.event_name) && 'ubuntu-26.04' || 'ubuntu-latest' }}\n`
    const neverOnPullRequests = /^    if: github\.event_name == '(?:push|merge_group)'(?!.*\|\|)/m

    // These take a machine only to report a failure, and this one comes sooner.
    const reportsOnly = (job: string) => job.includes("runs-on: ubuntu-24.04-arm\n")

    // A release's builds ask for it in their list of systems. What keeps each of them off pull requests is the test below.
    const releases = ["build-binaries", "check-binaries", "build-container", "caches"].map((name) => `rust-v2-release.yml ${name}`)

    const pullRequestsInTheLine = everyJob
      .filter(({ name, job }) => !neverOnPullRequests.test(job) && !releases.includes(name))
      .filter(({ job }) => job
        .replace(queueAndMain, "")
        .replace(/github\.event_name == 'merge_group' && [^|\n]*\|\|/, "")
        .match(/ubuntu-26\.04(?!-arm)/))
    expect(pullRequestsInTheLine.map(({ name }) => name)).toEqual([])

    // A landed release's short jobs have a line that nothing else joins, the queue included: among others they waited 5 to 9 minutes
    // (2 January 2027, ourostack/.github#922).
    const releaseLine = everyJob.filter(({ job }) => job.replace(/^\s*#.*\n/gm, "").includes("ubuntu-26.04-arm"))
    expect(releaseLine.map(({ name }) => name)).toEqual(["resolve-version", "release", "again", "ahead"].map((name) => `rust-v2-release.yml ${name}`))
    expect(releaseLine[0].job).toContain("runs-on: ${{ github.event_name == 'push' && 'ubuntu-26.04-arm' || 'ubuntu-24.04-arm' }}\n")

    const outsideTheLine = ["coverage.yml", "ax-xray.yml", "rust-v2-sim.yml", "v2-plugins.yml"]
      .flatMap(jobsIn)
      .filter(({ job }) => !reportsOnly(job))
      .filter(({ job }) => !job.includes(neverOnPullRequests.test(job) ? "runs-on: ubuntu-26.04\n" : queueAndMain))
    expect(["coverage.yml", "rust-v2-sim.yml"].flatMap(jobsIn).filter(({ job }) => reportsOnly(job)).map(({ name }) => name.split(" ")[1])).toEqual([
      "early-prepass", "early-static-checks", "integration", "early-integration-hermetic", "early-integration-windows-friends",
      "early-integration-eval-sandbox", "package-e2e", "early-sim-and-eval", "gate",
    ])
    expect(outsideTheLine.map(({ name }) => name)).toEqual([
      "coverage.yml changes", // others wait for it, and ubuntu-24.04 comes sooner
      "coverage.yml integration-windows-friends", // needs Windows
      "coverage.yml integration-eval-sandbox", // needs ubuntu-24.04
      "coverage.yml trust-canary", // runs only on the schedule
      "rust-v2-sim.yml sim-and-eval", // this and the next ask for ubuntu-24.04, which comes sooner
      "rust-v2-sim.yml lived-in",
    ])
  })

  it("waits for a release built ahead while its builds stand in line, and only when a Mac built it", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2-release.yml"), "utf8")
    const ahead = workflow.split("\n  ahead:\n")[1]
    const [step] = ahead.split("      - name: Wait while its builds stand in line\n")[1].split("\n\n")
    expect(ahead.indexOf("Wait while its builds stand in line")).toBeLessThan(ahead.indexOf("release_ahead.py find"))
    expect(step).toContain("continue-on-error: true")
    const script = step.split("        run: |\n")[1].replace(/^ {10}/gm, "")
    const bin = mkdtempSync(join(tmpdir(), "ahead-waits-"))
    try {
      // `gh` answers from two files with the real jq, and `python3` says what it was asked.
      writeFileSync(join(bin, "gh"), `#!/bin/bash\ncase "$2" in *name=ahead-apple-darwin-abc*) f=mac ;; *) f=queue ;; esac\njq -r "$4" "${bin}/$f"\n`)
      writeFileSync(join(bin, "python3"), '#!/bin/bash\necho "$@"\n')
      for (const name of ["gh", "python3"]) chmodSync(join(bin, name), 0o755)
      const asked = (mac: object[], queue: object[]) => {
        writeFileSync(join(bin, "mac"), JSON.stringify({ artifacts: mac }))
        writeFileSync(join(bin, "queue"), JSON.stringify({ workflow_runs: queue }))
        const ran = spawnSync("bash", ["-e", "-c", script], { encoding: "utf8", env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, GITHUB_REPOSITORY: "o/r", GITHUB_SHA: "abc" } })
        expect(ran.status, ran.stderr).toBe(0)
        return ran.stdout.trim()
      }
      const built = { expired: false }, gone = { expired: true }
      const inLine = { id: 7, status: "queued" }, done = { id: 8, status: "completed" }
      const waits = "engine/tools/release_mac.py wait --run 7 --commit abc"
      expect(asked([built], [inLine])).toBe(waits)
      expect(asked([gone, built], [done, inLine])).toBe(waits)
      expect(asked([gone], [inLine])).toBe("")
      expect(asked([], [inLine])).toBe("")
      expect(asked([built], [done])).toBe("")
      expect(asked([built], [])).toBe("")
    } finally {
      rmSync(bin, { recursive: true, force: true })
    }
  })

  it("builds a release, ahead and after the merge, in the line that no pull request joins", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2-release.yml"), "utf8")
    const job = (name: string) => workflow.split(`\n  ${name}:\n`)[1].split(/\n {2}[a-z]/)[0]

    // `ahead` stops waiting for the queue's build after 20 minutes, and on a busy morning pull requests' line took 31.
    const inPullRequestsLine = workflow.split("\njobs:\n")[1].replace(/^\s*#.*\n/gm, "").split(/^(?= {2}[a-z][\w-]*:\n)/m)
      .filter((text) => text.includes("ubuntu-latest"))
      .map((text) => text.trim().split(":")[0])
    expect(inPullRequestsLine).toEqual(["pr-dry-run"])
    expect(job("build-binaries")).toContain("{ runner: ubuntu-26.04, target: x86_64-unknown-linux-gnu }")

    // None of them ever runs on a pull request.
    for (const name of ["build-binaries", "build-container"]) expect(job(name)).toMatch(/^ {4}if: .* && github\.event_name != 'pull_request' && /m)
    expect(job("check-binaries")).toContain("needs.build-binaries.result != 'skipped'")
    expect(job("caches")).toContain("needs.ahead.outputs.libraries == 'changed'")
    expect(job("ahead")).toContain("if: github.event_name == 'push'\n")
  })

  it("starts the coverage shards without waiting for another job, and every step but the first asks whether they're needed", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const [head, steps] = workflow.split("\n  coverage-shard:\n")[1].split(/\n {2}\S/)[0].split("\n    steps:\n")

    expect(head).not.toContain("needs:")
    const afterLook = steps.split("      - *look\n")[1].split(/^ {6}- name: /m).slice(1)
    expect(afterLook.length).toBeGreaterThan(5)
    for (const step of afterLook) expect(step).toMatch(/^ {8}if: .*(steps\.look\.outputs\.typescript == 'true'|steps\.arrived\.outputs\.all == 'true'|steps\.clean\.outputs\.root != '')/m)
    expect(steps).toMatch(/if: steps\.look\.outputs\.typescript == 'true' && github\.event_name != 'push'\n {8}run: node \.github\/scripts\/typescript-checks\.cjs leave-out/)
  })

  it("runs the gate on a shard's machine only on the passed results of every shard in the run's first attempt", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const job = workflow.split("\n  coverage-shard:\n")[1].split(/\n {2}\S/)[0]
    const shards = JSON.parse(job.match(/shard: (\[.*\])/)![1])

    // The split, the count of results and both gates agree on how many shards there are.
    const counts = [...workflow.matchAll(/--count (\d+)/g), ...job.matchAll(/"\$here" = (\d+)/g)].map((match) => Number(match[1]))
    expect(counts).toEqual([shards.length, shards.length, shards.length, shards.length])

    // What failed tests leave behind goes by a name that is neither counted nor downloaded.
    const name = job.match(/name: \$\{\{ (.*coverage-shard.*) \}\}-\$\{\{ matrix\.shard \}\}/)![1]
    const uploaded = (outcome: string) => `${runInNewContext(name, { steps: { tests: { outcome } } })}-1`
    const counted = new RegExp(job.match(/test\("(.*?)"\)/)![1])
    const downloads = [...workflow.matchAll(/pattern: (coverage-\S+)\*/g)].map((match) => match[1])
    expect(downloads).toHaveLength(2)
    for (const [outcome, counts] of [["success", true], ["failure", false], ["cancelled", false], ["skipped", false]] as const) {
      expect(counted.test(uploaded(outcome))).toBe(counts)
      for (const prefix of downloads) expect(uploaded(outcome).startsWith(prefix)).toBe(counts)
    }

    expect(job.split("id: arrived\n")[1].split("\n")[0]).toContain("github.run_attempt == '1'")
    const gate = job.split("        id: gate\n")[1].split("\n\n")[0]
    expect(job.split("        id: clean\n")[1].split("\n")[0]).toContain("steps.download.outcome == 'success'")
    expect(gate).toContain("steps.clean.outcome == 'success'")
    // Two gates can run at once, so one that fails has to fail its shard.
    expect(gate).not.toContain("continue-on-error")
    // It says so last: a gate that fails ends the step before.
    expect(gate.trimEnd().split("\n").slice(-2).map((line) => line.trim())).toEqual([
      `node .github/scripts/coverage-gate-sharded.cjs merge --shards .coverage-shards --count ${shards.length} --static-checked`,
      'echo "verdict=passed" >> "$GITHUB_OUTPUT"',
    ])
  })

  it("skips `coverage` only when all it stands for passed and a shard of this attempt said so", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const head = workflow.split("\n  coverage:\n")[1].split("\n    steps:")[0]
    const condition = head.split("\n    if: >-\n")[1].split("\n    runs-on:")[0].replace(/needs\.([\w-]+)/g, 'needs["$1"]')
    const needed = [...head.split("    if:")[0].matchAll(/^ {6}- (\S+)$/gm)].map((match) => match[1])
    const runs = (verdict: string | undefined, results: Record<string, string> = {}, attempt = "1"): boolean => {
      const needs = Object.fromEntries(needed.map((name) => [name, { result: results[name] ?? "success", outputs: { verdict } }]))
      return runInNewContext(condition, { needs, cancelled: () => false, github: { event_name: "merge_group", run_attempt: attempt } })
    }

    expect(needed).toEqual(["prepass", "static-checks", "coverage-shard"])
    expect(runs("passed")).toBe(false)
    expect(runs("not-needed")).toBe(false)
    // The same files as the attempt before, so still not needed. But a pass could be that of results since replaced.
    expect(runs("not-needed", {}, "2")).toBe(false)
    expect(runs("passed", {}, "2")).toBe(true)
    // No shard found all results.
    for (const verdict of [undefined, ""]) expect(runs(verdict)).toBe(true)
    for (const verdict of ["passed", "not-needed"]) for (const job of needed) for (const result of ["failure", "cancelled", "skipped"]) expect(runs(verdict, { [job]: result })).toBe(true)
    // And then it reports that failure before anything else.
    const stop = workflow.split("      - name: Stop when the pre-pass or a shard failed\n")[1].split("\n")[0]
    for (const job of needed) expect(stop).toContain(`needs.${job}.result != 'success'`)
  })

  it("passes a required check without a machine only when nothing it stands for failed or was left out by mistake", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const head = (job: string): string => workflow.split(`\n  ${job}:\n`)[1].split("\n    steps:")[0]
    const needed = (job: string): string[] => [...head(job).split("    needs:\n")[1].split("    if:")[0].matchAll(/^ {6}- (\S+)$/gm)].map((match) => match[1])
    const runs = (job: string, typescript: string | undefined, results: Record<string, string>): boolean => {
      const body = head(job)
      const condition = body.split("\n    if: >-\n")[1].split("\n    runs-on:")[0].replace(/needs\.([\w-]+)/g, 'needs["$1"]')
      const needs = Object.fromEntries(needed(job).map((name) => [name, { result: results[name] ?? "success", outputs: { typescript } }]))
      return runInNewContext(condition, { needs, cancelled: () => false, github: { event_name: "merge_group" } })
    }

    for (const job of ["integration", "package-e2e"]) {
      // Its lanes are named after it, so one added later counts too.
      const tests = needed(job).filter((name) => name !== "changes")
      expect(tests).not.toEqual([])
      expect(tests.sort()).toEqual([...workflow.matchAll(/^ {2}([\w-]+):$/gm)].map((match) => match[1]).filter((name) => name.startsWith(`${job}-`)).sort())
      const steps = workflow.split(`\n  ${job}:\n`)[1].split(/\n {2}\S/)[0]
      for (const name of tests) {
        expect(head(name)).toContain("if: needs.changes.outputs.typescript == 'true'\n")
        expect(steps).toContain(`needs.${name}.result }}`)
      }
      const all = (result: string) => Object.fromEntries(tests.map((name) => [name, result]))
      // Nothing it reads changed, so its tests were skipped.
      expect(runs(job, "false", all("skipped"))).toBe(false)
      expect(runs(job, "true", all("success"))).toBe(false)
      for (const name of tests) for (const result of ["failure", "cancelled", "skipped"]) expect(runs(job, "true", { [name]: result })).toBe(true)
      // Nobody could say what changed, so the tests were skipped too.
      expect(runs(job, undefined, { changes: "failure", ...all("skipped") })).toBe(true)
      // It said so, and then didn't pass.
      for (const result of ["failure", "cancelled", "skipped"]) expect(runs(job, "false", { changes: result, ...all("skipped") })).toBe(true)
    }
  })

  it("says in the queue that a required check failed before its other jobs end, and can say nothing else", () => {
    const closing: Record<string, string> = { "rust-v2-sim": "gate" }
    const early = ["coverage.yml", "rust-v2-sim.yml"].flatMap((file) => {
      const workflow = readFileSync(join(process.cwd(), ".github", "workflows", file), "utf8")
      expect(new Set(workflow.match(/conclusion=\S+/g))).toEqual(new Set(["conclusion=failure"]))
      const body = (job: string): string => workflow.split(`\n  ${job}:\n`)[1].split(/\n {2}\S/)[0]
      return [...workflow.matchAll(/^ {2}early-([\w-]+):$/gm)].map(([, lane]) => {
        const job = body(`early-${lane}`)
        const check = job.match(/^ {6}CHECK: (\S+)$/m)![1]
        return { lane, job, check, needs: body(closing[check] ?? check).split("    needs:")[1].split("    if:")[0].match(/[\w-]{2,}/g) }
      })
    })

    expect(early.map(({ lane, check }) => `${lane}: ${check}`)).toEqual([
      "prepass: coverage",
      "static-checks: coverage",
      "integration-hermetic: integration",
      "integration-windows-friends: integration",
      "integration-eval-sandbox: integration",
      "sim-and-eval: rust-v2-sim",
    ])
    for (const { lane, job, needs } of early) {
      // It waits for that job alone, and the check itself fails for it too, so nothing takes the early word back.
      expect(job).toContain(`\n    needs: ${lane}\n`)
      expect(needs).toContain(lane)
      const condition = job.match(/^ {4}if: "(.*)"$/m)![1].replace(/needs\.([\w-]+)/g, 'needs["$1"]')
      const runs = (result: string, event = "merge_group"): boolean =>
        runInNewContext(condition, { needs: { [lane]: { result } }, cancelled: () => false, github: { event_name: event } })
      expect(runs("failure")).toBe(true)
      expect(runs("failure", "pull_request")).toBe(false)
      // A job that lost its machine may be run again and pass.
      for (const result of ["success", "cancelled", "skipped"]) expect(runs(result)).toBe(false)
      // Its token can write any check, so nothing that's being tested may run beside it.
      expect(job.split("    permissions:\n")[1].split(/^ {4}\w/m)[0]).toBe("      checks: write\n")
      expect(job.split("    steps:\n")[1].match(/^ {6}- .*/gm)).toEqual([expect.stringMatching(/^ {6}- ([&*]say-failed|name: Say that the required check failed)$/)])
    }
  })

  it("compares with everything that isn't on main yet, and runs everything outside pull requests and the queue", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const expression = workflow.split("        name: What the TypeScript checks read\n")[1].match(/BASE: \$\{\{ (.*) \}\}/)![1]
    const base = (event: string): string => runInNewContext(expression, { github: { event_name: event } })

    expect(base("pull_request")).toBe("HEAD^1")
    // Not the pull request just ahead: a pass on the last one lands them all.
    expect(base("merge_group")).toBe("origin/main")
    expect(base("push")).toBe("")
    expect(base("workflow_dispatch")).toBe("")
  })

  it("lets no change to the script decide that its own tests aren't needed", { timeout: 30_000 }, () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const step = workflow.split("        name: What the TypeScript checks read\n")[1].split("        run: |\n")[1].split("\n\n")[0]
    const dir = mkdtempSync(join(tmpdir(), "coverage-changes-"))
    const repo = join(dir, "repo")
    const scripts = join(repo, ".github", "scripts")
    const git = (...args: string[]) => execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], { cwd: repo, stdio: "pipe" })
    const commit = (file: string, text: string) => {
      writeFileSync(join(repo, file), text)
      git("add", "-A")
      git("commit", "-qm", "c")
    }
    const says = (base: string) => {
      const output = join(dir, "output")
      writeFileSync(output, "")
      execFileSync("bash", ["-eo", "pipefail", "-c", step], { cwd: repo, stdio: "pipe", env: { ...process.env, BASE: base, GITHUB_OUTPUT: output, RUNNER_TEMP: dir } })
      return readFileSync(output, "utf8").trim()
    }
    try {
      mkdirSync(join(repo, "engine"), { recursive: true })
      mkdirSync(scripts, { recursive: true })
      git("init", "-qb", "main")
      commit("engine/a.rs", "a")
      commit("engine/a.rs", "b")
      // The base has no script yet, or there is no base, as on main.
      expect(says("HEAD^1")).toBe("typescript=true")
      expect(says("")).toBe("typescript=true")
      copyFileSync(join(process.cwd(), ".github", "scripts", "typescript-checks.cjs"), join(scripts, "typescript-checks.cjs"))
      commit("engine/a.rs", "c")
      commit("engine/a.rs", "d")
      expect(says("HEAD^1")).toBe("typescript=false")
      commit(".github/scripts/typescript-checks.cjs", 'console.log("typescript=false")')
      expect(says("HEAD^1")).toBe("typescript=true")
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })

  it("leaves out of every job it can skip the files whose change skips it", () => {
    const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "coverage.yml"), "utf8")
    const skipped = workflow.split(/^(?=  [\w-]+:\n)/m).filter((job) => job.includes("if: needs.changes.outputs.typescript == 'true'\n"))

    expect(skipped.map((job) => job.trim().split(":")[0])).toEqual(["integration-hermetic", "integration-windows-friends", "integration-eval-sandbox", "package-e2e-npm"])
    for (const job of skipped) expect(job.split("- name: Setup Node\n")[0]).toMatch(/^ {6}- [&*]leave-out\n/m)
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
    expect(workflow).toContain('npm run release:preflight -- --base-ref "origin/${{ github.base_ref }}" --static-checked')
    expect(packageJson).toContain('"release:preflight": "node scripts/release-preflight.cjs"')
    // What --static-checked leaves out, the static-checks job has to run.
    expect(workflow).toContain("run: node .github/scripts/coverage-gate-sharded.cjs static")
    expect(JSON.parse(packageJson).scripts.lint).toContain("node scripts/quick-gates.cjs")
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
