import * as childProcess from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { afterEach, describe, expect, it } from "vitest"

const shim = path.resolve(__dirname, "../../../engine/tools/cargo")
const tempDirs: string[] = []

afterEach(() => {
  for (const dir of tempDirs.splice(0)) fs.rmSync(dir, { recursive: true, force: true })
})

function git(cwd: string, ...args: string[]) {
  return childProcess.execFileSync("git", args, { cwd, encoding: "utf8" }).trim()
}

// A clone whose origin is a local folder, a `gh` that answers as GitHub would, and a `rustup` that
// says it was the one called. gh 2.97 and later refuse to print a log, which holds colour codes,
// without --allow-escape-sequences, and older ones don't know that flag.
function setUp({ workflowOnMain = true, code = 0, finishes = true, answers = [] as string[], ghLogs = "refuses colours" } = {}) {
  const base = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "cargo-off-host-")))
  tempDirs.push(base)
  const bare = path.join(base, "origin.git")
  const repo = path.join(base, "repo")
  const bin = path.join(base, "bin")
  git(base, "init", "-q", "--bare", bare)
  git(base, "init", "-q", "-b", "main", repo)
  git(repo, "config", "user.name", "t")
  git(repo, "config", "user.email", "t@example.com")
  git(repo, "remote", "add", "origin", "https://github.com/acme/widgets.git")
  git(repo, "config", `url.${bare}.insteadOf`, "https://github.com/acme/widgets.git")
  fs.mkdirSync(path.join(repo, "engine/src"), { recursive: true })
  fs.mkdirSync(path.join(repo, ".github/workflows"), { recursive: true })
  if (workflowOnMain) fs.writeFileSync(path.join(repo, ".github/workflows/cargo-off-host.yml"), "")
  fs.writeFileSync(path.join(repo, "engine/Cargo.lock"), "")
  fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "old\n")
  git(repo, "add", ".")
  git(repo, "commit", "-qm", "first")
  git(repo, "push", "-q", "origin", "main")
  git(repo, "fetch", "-q", "origin")

  fs.mkdirSync(bin)
  fs.writeFileSync(path.join(bin, "rustup"), '#!/bin/bash\necho "on this Mac: $*"\n', { mode: 0o755 })
  const log = [
    '2026-12-22T19:00:00.0Z echo "@@cargo-begin $GITHUB_WORKSPACE"',
    "2026-12-22T19:00:01.0Z @@cargo-begin /home/runner/work/w/w",
    "2026-12-22T19:00:02.0Z error at /home/runner/work/w/w/engine/src/lib.rs",
    ...(finishes ? [`2026-12-22T19:00:03.0Z @@cargo-end ${code}`] : []),
    "2026-12-22T19:00:04.0Z Post job cleanup.",
  ].join("\n")
  fs.writeFileSync(path.join(base, "log"), log)
  fs.writeFileSync(
    path.join(bin, "gh"),
    `#!/bin/bash
case "$*" in
  *dispatches*) cat > "${base}/request"; git -C "${bare}" for-each-ref --format='%(refname)' refs/run > "${base}/refs"; echo 7 ;;
  *jobs/9/logs*)
    case "${ghLogs}, $*" in
      "refuses colours, "*--allow-escape-sequences*) ;;
      "refuses colours, "*) echo "the response contains terminal escape sequences" >&2; exit 1 ;;
      *--allow-escape-sequences*) echo "unknown flag: --allow-escape-sequences" >&2; exit 1 ;;
    esac
    cat "${base}/log" ;;
  *runs/7/jobs*) echo 9 ;;
  *runs/7*) next=$(head -1 "${base}/answers"); sed -i.bak 1d "${base}/answers"; echo "\${next:-completed}" ;;
esac
`,
    { mode: 0o755 },
  )
  // What GitHub says of the run, one answer a look, until it says it is completed.
  fs.writeFileSync(path.join(base, "answers"), answers.map((answer) => `${answer}\n`).join(""))
  fs.writeFileSync(path.join(bin, "sleep"), "#!/bin/bash\n", { mode: 0o755 })

  const cargo = (args: string[], cwd = path.join(repo, "engine"), extra: NodeJS.ProcessEnv = {}) =>
    childProcess.spawnSync(shim, args, {
      cwd,
      encoding: "utf8",
      env: { ...process.env, RUSTFLAGS: "", RUSTUP_TOOLCHAIN: "", ...extra, CARGO_HOME: base, PATH: `${bin}:${process.env.PATH}`, OURO_SIM_SEED: "42" },
    })
  const request = () => JSON.parse(fs.readFileSync(path.join(base, "request"), "utf8"))
  return { base, bare, repo, cargo, request }
}

// Each test starts dozens of git processes, which a busy Mac runs slowly.
describe("engine/tools/cargo", { timeout: 60_000 }, () => {
  it("runs a test on GitHub with the worktree's uncommitted files, and leaves the branch and index alone", () => {
    const { base, bare, repo, cargo, request } = setUp({ code: 101 })
    fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "edited\n")
    fs.writeFileSync(path.join(repo, "engine/src/new.rs"), "new\n")
    fs.writeFileSync(path.join(repo, "private-notes.txt"), "not engine code\n")
    const before = [git(repo, "status", "--porcelain"), git(repo, "rev-parse", "HEAD")]

    const run = cargo(["test", "-p", "a crate", "--manifest-path", `${repo}/engine/Cargo.toml`])

    expect(run.status).toBe(101)
    expect(run.stdout).toBe(`error at ${repo}/engine/src/lib.rs\n`)
    expect(run.stderr).toContain("src/new.rs")
    expect(run.stderr).toContain("https://github.com/acme/widgets/actions/runs/7")
    const { inputs } = request()
    expect(JSON.parse(inputs.args)).toEqual(["test", "-p", "a crate", "--manifest-path", "@root@/engine/Cargo.toml"])
    expect(inputs).toMatchObject({ os: "ubuntu-latest", dir: "engine/", "sim-seed": "42" })
    expect(git(bare, "show", `${inputs.sha}:engine/src/lib.rs`)).toBe("edited")
    expect(git(bare, "ls-tree", "-r", "--name-only", inputs.sha)).toContain("engine/src/new.rs")
    expect(git(bare, "ls-tree", "-r", "--name-only", inputs.sha)).not.toContain("private-notes")
    expect([git(repo, "status", "--porcelain"), git(repo, "rev-parse", "HEAD")]).toEqual(before)
    expect(fs.readFileSync(path.join(base, "refs"), "utf8")).toContain("refs/run/")
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
  })

  it("sends the commit itself when nothing is uncommitted, to the runner that was asked for", () => {
    const { repo, cargo, request } = setUp()
    expect(cargo(["on-macos", "clippy"]).status).toBe(0)
    expect(request().inputs).toMatchObject({ sha: git(repo, "rev-parse", "HEAD"), os: "macos-latest" })
    expect(cargo(["on-windows", "check"]).status).toBe(0)
    expect(request().inputs.os).toBe("windows-latest")
  })

  it.each([
    [["on-host", "test"], "test"],
    [["build", "--release"], "build --release"],
    [["test", "--no-run"], "test --no-run"],
    [["clippy", "--fix"], "clippy --fix"],
    [["check", "--message-format=json"], "check --message-format=json"],
  ])("runs %j on this Mac", (args, called) => {
    expect(setUp().cargo(args).stdout).toBe(`on this Mac: ${called}\n`)
  })

  it("keeps private files at home when run from the repository root, through a link too", () => {
    const { base, bare, repo, cargo, request } = setUp()
    fs.writeFileSync(path.join(repo, "private-notes.txt"), "mine\n")
    fs.symlinkSync(repo, path.join(base, "link"))
    for (const cwd of [repo, path.join(base, "link")]) {
      expect(cargo(["check", "--manifest-path", "engine/Cargo.toml"], cwd).status).toBe(0)
      expect(request().inputs.dir).toBe(".")
      expect(git(bare, "ls-tree", "-r", "--name-only", request().inputs.sha)).not.toContain("private-notes")
    }
  })

  it("runs on this Mac when the build is set up by variables the runner wouldn't see", () => {
    expect(setUp().cargo(["check"], undefined, { RUSTFLAGS: "-D warnings" }).stdout).toBe("on this Mac: check\n")
  })

  it("runs on this Mac outside a repository, or in one without the workflow", () => {
    const { base, cargo } = setUp({ workflowOnMain: false })
    expect(cargo(["test"]).stdout).toBe("on this Mac: test\n")
    expect(cargo(["test"], base).stdout).toBe("on this Mac: test\n")
  })

  it("waits for a run GitHub doesn't show yet, and gives up on one that is gone", () => {
    const missing = "gh: Not Found (HTTP 404)"
    expect(setUp({ answers: [missing, "queued"] }).cargo(["test"]).status).toBe(0)
    const gone = setUp({ answers: ["queued", missing] }).cargo(["test"])
    expect(gone.status).toBe(1)
    expect(gone.stderr).toContain("can't follow")
  })

  it.each(["refuses colours", "is older"])("reads the runner's output with a gh that %s", (ghLogs) => {
    const run = setUp({ code: 101, ghLogs }).cargo(["test"])
    expect(run.status).toBe(101)
    expect(run.stdout).toContain("error at ")
  })

  it("says so, and how to run it here, when the runner stops early", () => {
    const run = setUp({ finishes: false }).cargo(["test"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("the runner stopped before cargo finished")
    expect(run.stderr).toContain("cargo on-host test")
  })

  it("reports cargo's failure in the log without failing the run, so GitHub emails nobody", () => {
    const workflow = fs.readFileSync(path.resolve(__dirname, "../../../.github/workflows/cargo-off-host.yml"), "utf8")
    const step = workflow.slice(workflow.lastIndexOf("run: |") + "run: |".length)
    const { base } = setUp()
    fs.writeFileSync(path.join(base, "bin/cargo"), '#!/bin/bash\necho "cargo $*"\nexit 101\n', { mode: 0o755 })
    const run = childProcess.spawnSync("bash", ["--noprofile", "--norc", "-eo", "pipefail", "-c", step], {
      encoding: "utf8",
      env: { ...process.env, PATH: `${base}/bin:${process.env.PATH}`, ARGS: '["test","@root@/a"]', GITHUB_WORKSPACE: "/w" },
    })
    expect(run.stdout).toBe("@@cargo-begin /w\ncargo test /w/a\n\n@@cargo-end 101\n")
    expect(run.status).toBe(0)
  })
})
