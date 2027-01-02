import { execFileSync } from "child_process"
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "fs"
import { tmpdir } from "os"
import { delimiter, dirname, join } from "path"
import { runInNewContext } from "vm"

import { afterEach, beforeEach, describe, expect, it } from "vitest"

const stepScript = (workflow: string, step: string): string => {
  const lines = readFileSync(join(process.cwd(), ".github", "workflows", workflow), "utf8").split("\n")
  const named = lines.findIndex((line) => line === `      - name: ${step}` || line === `        name: ${step}`)
  if (named < 0) throw new Error(`${workflow} has no step "${step}"`)
  const body = lines.slice(lines.indexOf("        run: |", named) + 1)
  const end = body.findIndex((line) => line !== "" && !line.startsWith("          "))
  return body.slice(0, end).map((line) => line.slice(10)).join("\n")
}

let dir: string
let origin: string
let checkout: string

const git = (cwd: string, ...args: string[]): string =>
  execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", ...args], { cwd, encoding: "utf8", stdio: "pipe" }).trim()

// "engine/a.rs" writes that file, and "engine/a.rs=new" writes it differently.
const commit = (change: string): string => {
  const [file, text = file] = change.split("=")
  mkdirSync(dirname(join(origin, file)), { recursive: true })
  writeFileSync(join(origin, file), text)
  git(origin, "add", ".")
  git(origin, "commit", "-qm", change)
  return git(origin, "rev-parse", "HEAD")
}

const runStep = (workflow: string, step: string, env: Record<string, string>): string => {
  const output = join(dir, "output")
  const script = join(dir, "step.sh")
  writeFileSync(output, "")
  writeFileSync(script, stepScript(workflow, step))
  execFileSync("bash", ["-eo", "pipefail", script], {
    cwd: checkout,
    stdio: "pipe",
    env: { ...process.env, RUNNER_TEMP: dir, GITHUB_OUTPUT: output, GITHUB_REPOSITORY: "o/r", ...env },
  })
  return readFileSync(output, "utf8").trim()
}

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "engine-queue-"))
  origin = join(dir, "origin")
  checkout = join(dir, "checkout")
  mkdirSync(origin)
})

afterEach(() => rmSync(dir, { recursive: true, force: true }))

const outputs = (text: string): Record<string, string> =>
  Object.fromEntries(text.split("\n").map((line) => [line.slice(0, line.indexOf("=")), line.slice(line.indexOf("=") + 1)]))

describe("what the merge queue tests of the engine", () => {
  // main <- each entry's commits in turn, as the queue builds them. A runner checks out the last, two commits deep.
  const detect = (workflow: string, entries: (string | string[])[], alreadyOnMain = 0) => {
    const files = entries.flat()
    git(origin, "init", "-qb", "main")
    git(origin, "config", "uploadpack.allowAnySHA1InWant", "true")
    git(origin, "config", "uploadpack.allowFilter", "true")
    commit("README.md")
    git(origin, "checkout", "-qb", "queue")
    const shas = files.map(commit)
    if (alreadyOnMain) git(origin, "branch", "-f", "main", shas[alreadyOnMain - 1])
    git(dir, "clone", "-q", "--depth=2", "--branch=queue", `file://${origin}`, checkout)
    git(checkout, "config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*") // as actions/checkout sets it
    const base = shas[files.length - [entries.at(-1)!].flat().length - 1]!
    const { engine, same, at_once } = outputs(
      runStep(workflow, "Detect engine changes", {
        EVENT_NAME: "merge_group",
        MG_BASE_SHA: base,
        MG_BASE_REF: "refs/heads/main",
        MG_HEAD_SHA: shas.at(-1)!,
        WATCH_PATTERN: "^engine/",
      }),
    )
    if (workflow === "rust-v2.yml") {
      // A job that starts at once has a checkout of its own, one commit deep. It tests exactly when `changes` leaves it to these jobs.
      const atOnce = (BASE: string, WATCH_PATTERN = "^engine/"): string => {
        rmSync(checkout, { recursive: true, force: true })
        git(dir, "clone", "-q", "--depth=1", "--branch=queue", `file://${origin}`, checkout)
        git(checkout, "update-ref", "-d", "refs/remotes/origin/queue")
        git(checkout, "config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")
        const own = outputs(runStep(workflow, "See whether the engine changed", { BASE, WATCH_PATTERN }))
        expect(git(checkout, "for-each-ref", "refs/remotes/origin/main")).toBe("")
        return own.engine!
      }
      expect(atOnce(base)).toBe(String(at_once === "true"))
      for (const unknown of ["", "0".repeat(40)]) expect(atOnce(unknown)).toBe("true")
      expect(atOnce(base, "(")).toBe("true") // grep can't tell
    }
    return { engine, same: same?.split(" ").map((sha) => files[shas.indexOf(sha)]) }
  }

  it.each([
    ["rust-v2.yml", "docs/a.md", "engine/b.rs", "true"],
    ["rust-v2.yml", "docs/a.md", "docs/b.md", "false"],
    ["rust-v2-sim.yml", "engine/a.rs", "docs/b.md", "true"],
    ["rust-v2-sim.yml", "docs/a.md", "docs/b.md", "false"],
  ])("%s, with %s ahead of %s: engine=%s", (workflow, first, second, engine) => {
    expect(detect(workflow, [first, second])).toEqual({ engine, same: undefined })
  })

  it("takes a pass from any entry ahead with this very engine, and from no other", () => {
    expect(detect("rust-v2.yml", ["engine/a.rs", "engine/b.rs", "docs/c.md", "docs/d.md", "docs/e.md"])).toEqual({
      engine: "ahead",
      same: ["docs/d.md", "docs/c.md", "engine/b.rs"],
    })
  })

  it("takes a pass from ahead of commits that change the engine and put it back", () => {
    const putBack = ["engine/a.rs=new", "engine/a.rs", "docs/b.md"]
    expect(detect("rust-v2.yml", ["engine/a.rs", putBack])).toEqual({ engine: "ahead", same: ["engine/a.rs", "engine/a.rs"] })
  })

  it("takes a pass from ahead of another entry that changes the engine and puts it back", () => {
    const putBack = ["engine/a.rs=new", "engine/a.rs", "docs/b.md"]
    expect(detect("rust-v2.yml", ["engine/a.rs", putBack, "docs/c.md"])).toEqual({
      engine: "ahead",
      same: ["docs/b.md", "engine/a.rs", "engine/a.rs"],
    })
  })

  it.each(["rust-v2.yml", "rust-v2-sim.yml"])("%s doesn't test an engine change again once it's on main", (workflow) => {
    expect(detect(workflow, ["engine/a.rs", "docs/b.md"], 1).engine).toBe("false")
  })

  it("leaves no origin/main in rust-v2-sim's checkout, which the engine's build would read", () => {
    expect(detect("rust-v2-sim.yml", ["engine/a.rs"]).engine).toBe("true")
    expect(git(checkout, "branch", "-r", "--list", "origin/main")).toBe("")
  })
})

describe("the engine tests that start at once in the merge queue", () => {
  const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2.yml"), "utf8")
  const jobOf = (name: string) => workflow.split(`\n  ${name}:\n`)[1]!.split(/\n {2}[a-z]/)[0]!

  it.each(["rust", "install", "mac-code", "windows-clippy", "audit"])("%s has a twin that waits for no job and runs the same steps", (name) => {
    expect(jobOf(name)).toContain("\n    if: needs.changes.outputs.engine == 'true' && needs.changes.outputs.at_once != 'true'\n")
    const twin = `\n${jobOf(`${name}-at-once`)}\n`
    expect(twin).not.toMatch(/^ {4}needs:/m)
    expect(twin).toContain("\n    if: github.event_name == 'merge_group'\n")
    expect(twin).toContain(`\n    steps: *${name}-steps\n`)
  })

  it.each(["rust", "install", "mac-code", "windows-clippy", "audit"])("every later step of %s asks whether it's needed", (name) => {
    const steps = jobOf(name).split(/^(?= {6}- )/m).slice(1)
    const mine = steps.findIndex((step) => /^ {6}- [&*]mine\b/.test(step))
    expect(steps.slice(0, mine).every((step) => /^ {6}- (?:[&*]checkout|name: Checkout)\b/.test(step))).toBe(true)
    expect(steps.length).toBeGreaterThan(mine + 1)
    for (const step of steps.slice(mine + 1)) expect(step).toMatch(/^ {8}if: steps\.mine\.outputs\.engine != 'false'( && .+)?$/m)
  })
})

describe("rust-v2-sim's two jobs, which each ask whether the engine changed", () => {
  const workflow = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2-sim.yml"), "utf8")
  const jobOf = (name: string) => workflow.split(`\n  ${name}:\n`)[1]!.split(/\n {2}[a-z]/)[0]!

  it.each(["sim-and-eval", "lived-in"])("%s waits for no other job, and every later step asks whether it's needed", (name) => {
    const [head, steps] = jobOf(name).split("\n    steps:\n")
    expect(head).not.toMatch(/^ {4}(needs|if):/m)
    expect(head).toContain("engine: ${{ steps.detect.outputs.engine }}")
    const [, ...later] = steps!.split(/^ {6}- [&*]detect\n/m)[1]!.split(/^(?= {6}- )/m).filter((step, at) => at === 0 || step.trim())
    expect(later.length).toBeGreaterThan(5)
    for (const step of later) expect(step).toMatch(/^ {8}if: (failure\(\) && )?steps\.detect\.outputs\.engine == 'true'( && [^|]+)?$/m)
  })

  it("fails unless both jobs passed and both could tell", () => {
    const condition = jobOf("gate").match(/\n {4}if: >-\n((?: {6}.*\n)+)/)![1]!.replace(/needs\.([a-z-]+)\./g, 'needs["$1"].')
    const fails = (sim: [string, string], livedIn: [string, string]): boolean =>
      runInNewContext(condition, {
        always: () => true,
        fromJSON: JSON.parse,
        contains: (list: string[], item: string) => list.includes(item),
        needs: Object.fromEntries(
          Object.entries({ "sim-and-eval": sim, "lived-in": livedIn }).map(([job, [result, engine]]) => [job, { result, outputs: { engine } }]),
        ),
      })
    for (const engine of ["true", "false"]) expect(fails(["success", engine], ["success", engine])).toBe(false)
    for (const bad of [["failure", "true"], ["cancelled", "true"], ["skipped", ""], ["success", ""]] as [string, string][]) {
      expect(fails(bad, ["success", "true"])).toBe(true)
      expect(fails(["success", "true"], bad)).toBe(true)
    }
    mkdirSync(checkout)
    expect(() => runStep("rust-v2-sim.yml", "Evaluate rust-v2-sim gate", {})).toThrow("Command failed")
  })

  it("closes under a plain name, because GitHub reports a skipped job's name unevaluated", () => {
    expect(jobOf("gate")).toMatch(/^ {4}name: rust-v2-sim$/m)
  })
})

it("compares the advisories of a run by hand with main and with where its branch left it", () => {
  mkdirSync(checkout)
  expect(runStep("rust-v2.yml", "Detect engine changes", { EVENT_NAME: "workflow_dispatch", COMMIT_SHA: "abc" })).toBe("engine=true\nbase=main...abc")
})

it.each(["rust-v2-by-hand.yml", "rust-v2-pull-request.yml"])("lets %s start, by granting it all that the engine tests' jobs ask for", (caller) => {
  const asked = (workflow: string): string[] => {
    const text = readFileSync(join(process.cwd(), ".github", "workflows", workflow), "utf8")
    const blocks = [...text.matchAll(/^( *)permissions:\n((?:\1  .+\n)+)/gm)]
    return blocks.flatMap(([, , block]) => block!.trim().split(/\n */))
  }
  const granted = asked(caller).flatMap((each) => [each, each.replace("write", "read")])
  expect(asked("rust-v2.yml")).toContain("checks: write")
  expect(granted).toEqual(expect.arrayContaining(asked("rust-v2.yml")))
})

describe("waiting for the engine tests ahead", () => {
  // The queue is main <- engine <- docs <- near <- this entry. Each answer is what GitHub gives to one ask, and the last one
  // repeats. "refused" is a failed call, "hangs" one that never ends and "none" no runs. Only the commits the step names are
  // answered for, and each also has a passed push run and a passed run of another workflow, which prove nothing.
  const wait = (answers: string[], env: Record<string, string> = {}): { engine: string; asks: number } => {
    const bin = join(dir, "bin")
    mkdirSync(bin)
    mkdirSync(checkout)
    writeFileSync(join(dir, "answers.json"), JSON.stringify(answers))
    writeFileSync(join(dir, "asks"), "")
    writeFileSync(
      join(bin, "gh"),
      `#!/usr/bin/env bash
[[ "$1 $2 $3 $5" == "api graphql -F --jq" ]] || exit 9
printf . >> "${dir}/asks"
exec node -e '
const { readFileSync, statSync } = require("fs")
const answers = JSON.parse(readFileSync("${dir}/answers.json", "utf8"))
const answer = answers[Math.min(statSync("${dir}/asks").size, answers.length) - 1]
if (answer === "refused") process.exit(1)
if (answer === "hangs") setTimeout(() => {}, 600000)
else {
  const [query, , filter] = process.argv.slice(1)
  const asked = [...readFileSync(query.replace("query=@", ""), "utf8").matchAll(/object\\(oid: "(.+?)"\\)/g)].map((match) => match[1])
  const run = (event, workflow, status, conclusion) => ({
    status, conclusion, workflowRun: { event, url: "https://github.com/o/r/actions/runs/1", workflow: { resourcePath: "/o/r/actions/workflows/" + workflow } },
  })
  const runs = answer === "none" ? [] : answer.split(", ").map((text) => text.split(" "))
  const repository = Object.fromEntries(asked.map((oid) => ["c" + oid, {
    oid,
    checkSuites: { nodes: [
      run("push", "rust-v2.yml", "COMPLETED", "SUCCESS"),
      run("merge_group", "rust-v2-sim.yml", "COMPLETED", "SUCCESS"),
      ...runs.filter(([sha]) => sha === oid).map(([, status, conclusion]) => run("merge_group", "rust-v2.yml", status.toUpperCase(), conclusion === "null" ? null : conclusion.toUpperCase())),
    ] },
  }]))
  const { stdout, status } = require("child_process").spawnSync("jq", ["-r", filter], { input: JSON.stringify({ data: { repository: { gone: null, ...repository } } }), encoding: "utf8" })
  process.stdout.write(stdout)
  process.exitCode = status
}
' "$4" "$5" "$6"
`,
    )
    // macOS has no timeout of its own.
    writeFileSync(join(bin, "timeout"), `#!/usr/bin/env perl\nalarm shift; exec @ARGV;\n`)
    for (const name of ["gh", "timeout"]) chmodSync(join(bin, name), 0o755)
    const { engine } = outputs(
      runStep("rust-v2.yml", "Wait for the engine tests ahead", {
        PATH: `${bin}${delimiter}${process.env.PATH}`,
        MG_BASE_SHA: "near",
        SAME: "near docs engine",
        ASK_SECONDS: "60",
        POLL_SECONDS: "0",
        WAIT_SECONDS: "600",
        ...env,
      }),
    )
    return { engine, asks: readFileSync(join(dir, "asks"), "utf8").length }
  }
  const going = "near queued null, docs in_progress null, engine in_progress null"

  it.each([
    ["passes as soon as the engine change does, whatever is between", [going, "near queued null, docs in_progress null, engine completed success"], "false", 2],
    ["waits for the next in line when the engine change was cancelled", ["near queued null, docs in_progress null, engine completed cancelled", "near queued null, docs completed success"], "false", 2],
    ["tests everything when none of them passed", [going, "near completed cancelled, docs completed failure, engine completed failure"], "true", 2],
    ["takes nothing from another engine's run, a push's or another workflow's", ["other completed success, near completed failure"], "true", 1],
    ["asks again when GitHub refuses a few times", ["refused", "none", "refused", going, "refused", "near completed success"], "false", 6],
    ["tests everything when GitHub gives no answer", ["refused"], "true", 4],
  ])("%s", (_, answers, engine, asks) => {
    expect(wait(answers)).toEqual({ engine, asks })
  })

  it("doesn't hang with GitHub", () => {
    expect(wait(["hangs"], { ASK_SECONDS: "1" })).toMatchObject({ engine: "true" })
  })

  it("tests everything when they take too long", () => {
    expect(wait([going], { WAIT_SECONDS: "2", POLL_SECONDS: "1" }).engine).toBe("true")
  })
})

describe("the slices of the engine's tests", () => {
  const text = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2.yml"), "utf8")
  const match = (pattern: RegExp): string => {
    const found = pattern.exec(text)
    if (!found) throw new Error(`rust-v2.yml has no ${pattern}`)
    return found[1]!
  }

  // Without the part about a job that started at once.
  const conditionOf = (step: string): string =>
    match(new RegExp(`\\n {6}- name: ${step}\\n {8}if: steps\\.mine\\.outputs\\.engine != 'false' && (.*)\\n`))

  const slicesOf = (os: string, name = "SLICES"): number => {
    const count = match(new RegExp(`\\n {6}${name}: \\$\\{\\{ (.*) \\}\\}\\n`)).replaceAll("matrix.os", JSON.stringify(os)).replaceAll("==", "===")
    return new Function(`return ${count}`)() as number
  }

  // With one missing its tests would never run, and nothing would say so.
  it.each(["ubuntu-latest", "macos-latest", "windows-latest"])("%s has a job for each one", (os) => {
    const listed = JSON.parse(match(/\n {8}slice: (\[.*\])\n/)) as number[]
    const excluded = match(/\n {8}exclude:\n((?: {10}.*\n)+)/)
      .trimEnd()
      .split("\n")
      .map((line) => /^ {10}- \{ os: ((?:ubuntu|macos|windows)-latest), slice: (\d+) \}$/.exec(line) ?? expect.fail(`can't read "${line}"`))
      .filter((entry) => entry[1] === os)
      .map((entry) => Number(entry[2]))
    expect(listed.filter((slice) => !excluded.includes(slice))).toEqual(Array.from({ length: slicesOf(os) }, (_, at) => at + 1))
  })

  // GitHub reads one that doesn't exist as empty, so a step that asks for it never runs, and nothing says so.
  it("leave no step that asks for a matrix value they don't have", () => {
    const asked = [...text.matchAll(/\bmatrix\.(\w+)/g)].map(([, name]) => name!)
    expect([...new Set(asked)].sort()).toEqual(["os", "slice"])
  })

  // A step that asks for a slice its system hasn't got never runs either. Windows shares these out to stay under ten minutes.
  it.each([
    ["Format", [1], [1], [8]],
    ["Clippy", [], [1], []],
    ["Test the examples in the documentation", [1], [], [1]],
    ["Run the default-trust shell in a disposable AppContainer", [], [], [1]],
    ["Concurrent database opening with native locks and no disk syncs", [1], [1], [4]],
  ])("run %s where they should", (step, ...where) => {
    const condition = conditionOf(step).replaceAll("==", "===").replaceAll("!=", "!==")
    const runs = new Function("matrix", `const github = { ref: "" }; return ${condition}`) as (matrix: { os: string; slice: number }) => boolean
    const found = ["ubuntu-latest", "macos-latest", "windows-latest"].map((os) =>
      Array.from({ length: slicesOf(os) }, (_, at) => at + 1).filter((slice) => runs({ os, slice })))
    expect(found).toEqual(where)
  })

  // That test has a target folder of its own, which only the job that runs it fills. A slice with only the daemon's tests
  // compiles too little for the others.
  it("save main's cache from the one that opens databases at once, which compiles every test", () => {
    const slice = conditionOf("Concurrent database opening with native locks and no disk syncs")
    for (const os of ["ubuntu-latest", "windows-latest"]) {
      const saves = new Function("matrix", `return ${slice.replaceAll("==", "===")}`) as (matrix: { os: string; slice: number }) => boolean
      for (let at = slicesOf(os, "REST") + 1; at <= slicesOf(os); at++) expect(saves({ os, slice: at })).toBe(false)
    }
    for (const step of ["Leave out of the cache what no run can use", "Save main's cargo cache"]) {
      expect(conditionOf(step)).toBe(`github.ref == 'refs/heads/main' && ${slice} && steps.cargo.outputs.cache-hit != 'true'`)
    }
  })

  // A share that no job takes would never run, and nothing would say so.
  it.each(["ubuntu-latest", "windows-latest"])("%s deals out every share of both halves once", (os) => {
    const bin = mkdtempSync(join(tmpdir(), "slices-"))
    writeFileSync(join(bin, "cargo"), '#!/bin/sh\nprintf "%s\\n" "$*"\n', { mode: 0o755 })
    const [slices, rest] = [slicesOf(os), slicesOf(os, "REST")]
    const asked = Array.from({ length: slices }, (_, at) => execFileSync("bash", ["-euc", stepScript("rust-v2.yml", "Test")], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      env: { PATH: `${bin}:${process.env.PATH}`, SLICE: `${at + 1}`, SLICES: `${slices}`, REST: `${rest}`, THREADS: "8" },
    }).trim())
    rmSync(bin, { recursive: true })
    const shares = (tests: string, count: number): string[] => Array.from({ length: count }, (_, at) =>
      `nextest run --workspace --locked ${tests} --partition hash:${at + 1}/${count} --test-threads 8 --no-fail-fast --no-output-indent`)
    expect(asked).toEqual([
      ...shares("-E not binary_id(=ouro-daemon::ouro-daemon)", rest),
      ...shares("--test ouro-daemon -E binary_id(=ouro-daemon::ouro-daemon)", slices - rest),
    ])
  })
})

describe("the closing job of rust-v2.yml", () => {
  const tests = ["rust", "mac-code", "windows-clippy", "install", "audit"]
  const text = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2.yml"), "utf8")
  const gate = text.slice(text.indexOf("\n  failed:\n"))

  const twins = ["rust-at-once", "mac-code-at-once", "windows-clippy-at-once", "install-at-once", "audit-at-once"]
  const condition = /\n    if: >-\n((?: {6}.*\n)+)/.exec(gate)![1]!

  // `atOnce` has the results of the jobs that started at once, when `changes` left the tests to them.
  const holds = (expression: string, changes: string, engine: string, results: string[], event = "merge_group", atOnce?: string[]): boolean => {
    const values: Record<string, string> = { "changes.result": changes, "changes.outputs.engine": engine, "github.event_name": event }
    values["changes.outputs.at_once"] = atOnce ? "true" : ""
    twins.forEach((job, at) => (values[`${job}.result`] = atOnce?.[at] ?? "success"))
    tests.forEach((job, at) => (values[`${job}.result`] = results[at]!))
    return new Function(`return ${expression
      .replace(/(?:needs|jobs)\['([\w-]+)'\]/g, (_, job: string) => `needs.${job}`)
      .replace(/github\.event_name|(?:needs|jobs)\.[\w.-]+/g, (name) => JSON.stringify(values[name.replace(/^(needs|jobs)\./, "")]))
      .replace("always()", "true")
      .replace(/([!=])=/g, "$1==")}`)() as boolean
  }

  // Whether the job runs and, if it does, whether its step passes. GitHub counts a skipped job as a pass.
  const report = (changes: string, engine: string, results: string[], event = "merge_group"): "skipped" | "passes" | "fails" => {
    const runs = holds(condition, changes, engine, results, event)
    // What a pull request's `rust-v2` goes by has to say the same.
    const passed = /\n      passed:\n(?:.*\n){2} +\$\{\{([^}]+)\}\}/.exec(text)?.[1]
    if (event === "pull_request") return holds(passed!, changes, engine, results, event) ? "passes" : "fails"
    if (!runs) return "skipped"
    mkdirSync(checkout, { recursive: true })
    const values: Record<string, string> = { "needs.changes.result": changes, "needs.changes.outputs.engine": engine }
    tests.forEach((job, at) => (values[`needs.${job}.result`] = results[at]!))
    const env = Object.fromEntries([...gate.matchAll(/^ {10}(\w+): \$\{\{ (needs\.\S+) \}\}$/gm)].map(([, key, name]) => [key!, values[name!]!]))
    env.GITHUB_EVENT_NAME = event
    try {
      runStep("rust-v2.yml", "Say what didn't pass", env)
      return "passes"
    } catch {
      return "fails"
    }
  }
  const all = (result: string): string[] => tests.map(() => result)

  it("is skipped when everything passed, or there was nothing to test", () => {
    expect(report("success", "true", all("success"))).toBe("skipped")
    expect(report("success", "false", all("skipped"))).toBe("skipped")
  })

  it("fails for anything else", () => {
    for (const bad of ["failure", "cancelled", "skipped"]) {
      tests.forEach((_, at) => {
        expect(report("success", "true", all("success").with(at, bad))).toBe("fails")
        expect(report("success", "true", all("success").with(at, bad), "pull_request")).toBe("fails")
      })
      expect(report(bad, "", all("skipped"))).toBe("fails")
      expect(report(bad, "false", all("skipped"))).toBe("fails")
      expect(report(bad, "false", all("skipped"), "pull_request")).toBe("fails")
    }
    expect(report("success", "", all("skipped"))).toBe("fails")
    expect(report("success", "", all("skipped"), "pull_request")).toBe("fails")
  })

  it("requires every check on every event", () => {
    expect(report("success", "true", all("success"), "pull_request")).toBe("passes")
    expect(report("success", "false", all("skipped"), "pull_request")).toBe("passes")
    for (const event of ["merge_group", "push", "workflow_dispatch"]) {
      expect(report("success", "true", all("success"), event)).toBe("skipped")
      for (const bad of ["failure", "cancelled", "skipped"]) {
        tests.forEach((_, at) => expect(report("success", "true", all("success").with(at, bad), event)).toBe("fails"))
      }
    }
  })

  it("goes by the jobs that started at once exactly when `changes` leaves the tests to them", () => {
    const passed = twins.map(() => "success")
    expect(holds(condition, "success", "true", all("skipped"), "merge_group", passed)).toBe(false)
    for (const bad of ["failure", "cancelled", "skipped"]) {
      expect(holds(condition, bad, "true", all("skipped"), "merge_group", passed)).toBe(true)
      twins.forEach((_, at) => expect(holds(condition, "success", "true", all("success"), "merge_group", passed.with(at, bad))).toBe(true))
    }
    // Otherwise they may have passed without testing anything.
    expect(holds(condition, "success", "true", all("skipped"))).toBe(true)
  })

  // GitHub reads a job that isn't listed as empty.
  it("waits for every job it goes by", () => {
    expect(/\n    needs: \[(.+)\]\n/.exec(gate)![1]!.split(", ").sort()).toEqual(["changes", ...tests, ...twins].sort())
  })

  it("has a plain name, because GitHub reports a skipped job's name unevaluated", () => {
    expect(/\n    name: (.+)\n/.exec(gate)![1]).toBe("rust-v2 failed")
  })
})

describe("the job that waits for Linux and Windows in the merge queue", () => {
  // Each answer is the run's other jobs at one look, and the last one repeats. GitHub lists posted checks with them.
  const wait = (...answers: string[]): { result: string; looks: number } => {
    const bin = join(dir, "bin")
    mkdirSync(bin)
    mkdirSync(checkout, { recursive: true })
    answers.forEach((answer, at) => {
      const jobs = answer.split(", ").map((job) => {
        const [name, conclusion] = job.split(": ")
        const link = name!.startsWith("posted ") ? "https://github.com/o/r/runs/2" : "https://github.com/o/r/actions/runs/1/job/2"
        // `changes` has a step for each thing it can say, and "at once: success" is that job saying the first. It says so before it ends.
        const says = { "at once": "The jobs that started at once count", nothing: "Nothing to test" }
        const steps = Object.entries(says).map(([said, step]) => ({ name: step, conclusion: said === name ? "success" : "skipped" }))
        return { name: name! in says || name === "changes" ? "rust-v2 changes" : name!.replace("posted ", ""), steps, conclusion: conclusion === "going" ? null : conclusion, html_url: link }
      })
      const own = { name: "rust-v2 on Linux and Windows", conclusion: null, html_url: "https://github.com/o/r/actions/runs/1/job/1" }
      writeFileSync(join(dir, `answer-${at + 1}`), answer === "refused" ? "" : JSON.stringify({ jobs: [own, ...jobs] }))
    })
    writeFileSync(
      join(bin, "gh"),
      `#!/usr/bin/env bash
n=$(($(cat "${dir}/looks" 2>/dev/null || echo 0) + 1)); echo "$n" > "${dir}/looks"
[ "$n" -le ${answers.length} ] || n=${answers.length}
[ -s "${dir}/answer-$n" ] || exit 1
while [ "$1" != --jq ]; do shift; done
exec jq -r "$2" "${dir}/answer-$n"
`,
    )
    writeFileSync(join(bin, "timeout"), '#!/usr/bin/env bash\nshift\nexec "$@"\n')
    for (const command of ["gh", "timeout"]) chmodSync(join(bin, command), 0o755)
    const { result } = outputs(runStep("rust-v2.yml", "Wait for Linux and Windows", { PATH: `${bin}${delimiter}${process.env.PATH}`, LOOK_SECONDS: "0", GITHUB_RUN_ID: "1", GITHUB_RUN_ATTEMPT: "1" }))
    return { result: result!, looks: Number(readFileSync(join(dir, "looks"), "utf8")) }
  }

  it.each<[string, string[], string, number]>([
    ["passes only once GitHub has worked out that everything did", ["at once: going, slice 1 (at once): success", "at once: success, slice 1 (at once): success, slice 2 (at once): success", "at once: success, slice 1 (at once): success, rust-v2 failed: skipped"], "success", 3],
    ["passes once there's nothing to test, whoever still waits for a machine or failed", ["nothing: going, slice 1 (at once): failure", "nothing: success, slice 1 (at once): failure, slice 2 (at once): going, rust-v2 failed: going"], "success", 2],
    ["fails at the first failure, while others go on", ["at once: success, slice 1 (at once): failure, slice 2 (at once): going"], "failure", 1],
    ["fails for one that was cancelled", ["at once: success, slice 1 (at once): cancelled, rust-v2 failed: going"], "failure", 1],
    ["fails when `changes` did", ["changes: timed_out, slice 1 (at once): going"], "failure", 1],
    ["fails when `changes` did after it found nothing to test", ["nothing: timed_out, slice 1 (at once): success, rust-v2 failed: going"], "failure", 1],
    ["never passes beside a failure", ["changes: success, slice 1: timed_out, rust-v2 failed: skipped"], "failure", 1],
    ["goes by the other jobs when they count", ["changes: going, slice 1 (at once): failure", "changes: success, slice 1 (at once): failure, slice 1: going", "changes: success, slice 1 (at once): failure, slice 1: failure"], "failure", 3],
    ["isn't failed by a Mac's check, which GitHub lists here too", ["at once: success, posted rust-v2 on macOS: neutral, slice 1 (at once): going", "at once: success, posted rust-v2 on macOS: failure, slice 1 (at once): success, rust-v2 failed: skipped"], "success", 2],
    ["isn't passed by a check that was posted", ["at once: success, posted rust-v2 failed: skipped, slice 1 (at once): going", "at once: success, slice 1 (at once): failure"], "failure", 2],
    ["looks again when GitHub doesn't answer", ["refused", "at once: success, rust-v2 failed: going", "at once: success, rust-v2 failed: skipped"], "success", 3],
  ])("%s", (_, answers, result, looks) => {
    expect(wait(...answers)).toEqual({ result, looks })
  })

  it("knows the jobs that started at once, and what `changes` says, by their names", () => {
    const text = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2.yml"), "utf8")
    const names = [...text.matchAll(/\n {2}([\w-]+):\n(?: {4}#.*\n)* {4}name: (.+)\n/g)]
    expect(names.length).toBeGreaterThan(10)
    for (const [, job, name] of names) expect([job, name!.endsWith("at once)")]).toEqual([job, job!.endsWith("-at-once")])
    for (const step of ["The jobs that started at once count", "Nothing to test"]) expect(text).toContain(`\n      - name: ${step}\n`)
  })

  it("isn't failed by a step that only helps, such as a download that hangs", () => {
    const job = /\n  others:\n([\s\S]+)$/.exec(readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2.yml"), "utf8"))![1]!
    const steps = job.split(/\n {6}- /).slice(1)
    const decides = steps.filter((step) => !/^ {8}continue-on-error: true\n/m.test(step)).map((step) => /name: (.+)/.exec(step)![1])
    expect(decides).toEqual(["Wait for Linux and Windows", "Pass if they did"])
    for (const step of steps.filter((step) => step.includes("continue-on-error"))) expect(step).toMatch(/^ {8}timeout-minutes: [1-5]\n/m)
  })
})

describe("a pull request's required check `rust-v2`", () => {
  const text = readFileSync(join(process.cwd(), ".github", "workflows", "rust-v2-pull-request.yml"), "utf8")

  // A skip passes, and in the merge queue that would land a change no Mac has seen.
  it("never runs in the merge queue", () => {
    expect(/\non:\n((?: .*\n)+)/.exec(text)![1]).toBe("  pull_request:\n")
  })

  it("is skipped only when rust-v2.yml said that everything passed", () => {
    expect(text).toContain("\n    name: rust-v2\n    needs: tests\n    if: always() && needs.tests.outputs.passed != 'true'\n")
  })
})
