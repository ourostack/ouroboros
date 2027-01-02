import * as childProcess from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { afterEach, describe, expect, it } from "vitest"

const shim = path.resolve(__dirname, "../../../engine/tools/cargo")
const privateRepo = "ourostack/ouroboros-private-builds"
const privateUrl = `https://github.com/${privateRepo}.git`
const tempDirs: string[] = []
const env = { ...process.env, GIT_ALLOW_PROTOCOL: "file", GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" }

afterEach(() => {
  for (const dir of tempDirs.splice(0)) fs.rmSync(dir, { recursive: true, force: true })
})

function git(cwd: string, ...args: string[]) {
  if (cwd.endsWith(".git")) args.unshift("--git-dir=.")
  return childProcess.execFileSync("git", args, { cwd, env, encoding: "utf8" }).trim()
}

function requireCommitTips(bare: string) {
  fs.writeFileSync(path.join(bare, "hooks/pre-receive"), `#!/bin/bash
while read -r old new ref; do
  [[ "$ref" == refs/run/* && "$new" =~ [^0] ]] || continue
  kind=$(git cat-file -t "$new") || exit 1
  if [ "$kind" != commit ]; then
    echo "fatal error in commit_refs_rules: $ref points to a $kind" >&2
    exit 1
  fi
  echo "$new" >> received
done
`, { mode: 0o755 })
}

function checkOwner(bare: string, owner: string, source: string) {
  expect(git(bare, "cat-file", "-t", owner)).toBe("commit")
  expect(git(bare, "show", "-s", "--format=%P", owner)).toBe(source)
  expect(git(bare, "rev-parse", `${owner}^{tree}`)).toBe(git(bare, "rev-parse", `${source}^{tree}`))
  const identity = "cargo-off-host <cargo-off-host@localhost>"
  expect(git(bare, "show", "-s", "--format=%an <%ae>%n%cn <%ce>", owner)).toBe(`${identity}\n${identity}`)
}

// What `cargo metadata` says about a workspace of two packages, one of them left out of its default members.
function writeMetadata(base: string) {
  fs.writeFileSync(path.join(base, "repo/engine/Cargo.lock"), ["alpha", "beta", "serde"].map((name) => `[[package]]\nname = "${name}"\n`).join("\n"))
  fs.writeFileSync(path.join(base, "cargo-metadata"), JSON.stringify({
    workspace_root: path.join(base, "repo/engine"),
    workspace_members: ["a", "b"], workspace_default_members: ["a"],
    packages: [
      { id: "a", name: "alpha", targets: [{ name: "alpha", kind: ["lib"] }, { name: "alpha-test", kind: ["test"] }], dependencies: [{ name: "just-added" }] },
      { id: "b", name: "beta", targets: [{ name: "beta-test", kind: ["test"] }] },
    ],
  }))
}

// A clone whose origin is a local folder, a `gh` that answers as GitHub would, and a `rustup` that
// says it was the one called. gh 2.97 and later refuse to print a log, which holds colour codes,
// without --allow-escape-sequences, and older ones don't know that flag.
function setUp({ workflowOnMain = true, code = 0, finishes = true, answers = [] as string[], ghLogs = "refuses colours", dispatch = "ok", privateBuild = false } = {}) {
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
  fs.writeFileSync(path.join(repo, "engine/Cargo.toml"), "[workspace]\n")
  fs.writeFileSync(path.join(repo, "engine/Cargo.lock"), "")
  fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "old\n")
  git(repo, "add", ".")
  git(repo, "commit", "-qm", "first")
  git(repo, "push", "-q", "origin", "main")
  git(repo, "fetch", "-q", "origin")

  fs.mkdirSync(bin)
  const builds = path.join(base, "builds.git")
  const target = privateBuild ? builds : bare
  if (privateBuild) {
    git(base, "init", "-q", "--bare", builds)
    requireCommitTips(bare)
    requireCommitTips(builds)
    fs.writeFileSync(path.join(base, "metadata"), JSON.stringify({ full_name: privateRepo, visibility: "private", fork: false }))
    // Keep Git's URL checks real. Only the transport sees a local stand-in for GitHub.
    fs.writeFileSync(path.join(bin, "git"), `#!/bin/bash
export PATH="\${PATH#*:}"
case " $* " in
  *" push "*|*" ls-remote --refs "*)
    echo "$*" >> "${base}/transfers"
    exec git -c "url.${builds}.insteadOf=${privateUrl}" "$@" ;;
  *) exec git "$@" ;;
esac
`, { mode: 0o755 })
  }
  fs.writeFileSync(path.join(bin, "rustup"), `#!/bin/bash
if [ "\${1-}" = metadata ]; then
  [ -f "${base}/cargo-metadata" ] && cat "${base}/cargo-metadata"
  exit $?
fi
echo local >> "${base}/calls"
echo "on this Mac: $*"
`, { mode: 0o755 })
  const workspace = privateBuild ? "/home/runner/work/ouroboros-private-builds/ouroboros-private-builds" : "/home/runner/work/w/w"
  const log = [
    '2026-12-22T19:00:00.0Z echo "@@cargo-begin $GITHUB_WORKSPACE"',
    `2026-12-22T19:00:01.0Z @@cargo-begin ${workspace}`,
    `2026-12-22T19:00:02.0Z error at ${workspace}/engine/src/lib.rs`,
    ...(finishes ? [`2026-12-22T19:00:03.0Z @@cargo-end ${code}`] : []),
    "2026-12-22T19:00:04.0Z Post job cleanup.",
  ].join("\n")
  fs.writeFileSync(path.join(base, "log"), log)
  fs.writeFileSync(path.join(base, "calls"), "")
  fs.writeFileSync(path.join(base, "trace"), "")
  fs.writeFileSync(path.join(base, "clock"), "0")
  fs.writeFileSync(path.join(bin, "date"), `#!/bin/bash\necho $((1700000000 + $(cat "${base}/clock")))\n`, { mode: 0o755 })
  fs.writeFileSync(path.join(bin, "sleep"), `#!/bin/bash\necho $(($(cat "${base}/clock") + $1)) > "${base}/clock"\n`, { mode: 0o755 })
  fs.writeFileSync(path.join(bin, "timeout"), `#!/bin/bash
if [ "$1" = -s ] && [ "$2" = KILL ]; then shift 2; fi
export CALL_LIMIT=$1
shift
exec "$@"
`, { mode: 0o755 })
  fs.writeFileSync(
    path.join(bin, "gh"),
    `#!/bin/bash
echo "\${GH_HOST:-github.com} $*" >> "${base}/api"
record() {
  echo "$1 $(cat "${base}/clock") \${CALL_LIMIT:-unbounded}" >> "${base}/trace"
  if [ -f "${base}/$1.delay" ]; then
    delay=$(cat "${base}/$1.delay")
    if [ "$delay" -ge "\${CALL_LIMIT:-9999}" ]; then sleep "$CALL_LIMIT"; exit 124; fi
    sleep "$delay"
  fi
  if [ -f "${base}/$1.error" ]; then
    echo "$(cat "${base}/$1.error")" >&2
    if [ -f "${base}/$1.term" ]; then kill -TERM "$LAUNCHER_PID" || exit 1; fi
    mv "${base}/$1.error" "${base}/$1.failed"
    if [ -f "${base}/$1.timeout" ]; then
      sleep "$CALL_LIMIT"
      exit "$(cat "${base}/$1.timeout")"
    fi
    exit 1
  fi
  if [ -f "${base}/$1.stall" ]; then
    sleep "\${CALL_LIMIT:-9999}"
    cat "${base}/$1.stall"
    exit 124
  fi
}
case "$*" in
  "api repos/${privateRepo}") cat "${base}/metadata" ;;
  *dispatches*)
    echo dispatch >> "${base}/calls"
    cat > "${base}/request"
    git --git-dir="${target}" for-each-ref --format='%(refname)' refs/run > "${base}/refs"
    record dispatch
    case "${dispatch}" in
      move) git --git-dir="${bare}" update-ref "$(cat "${base}/refs")" refs/heads/main ;;
      replace)
        ref=$(cat "${base}/refs")
        tip=$(git --git-dir="${bare}" rev-parse "$ref") || exit 1
        if [ -s "${base}/owners" ]; then
          git --git-dir="${bare}" update-ref -d "$ref" "$tip" &&
            git --git-dir="${bare}" update-ref "$ref" "$(head -1 "${base}/owners")" "" || exit 1
        fi
        echo "$tip" >> "${base}/owners" ;;
      checkout)
        git init -q "${base}/runner" &&
          git -C "${base}/runner" fetch -q --no-tags --depth=1 "${target}" "$(jq -r .inputs.sha "${base}/request")" &&
          git -C "${base}/runner" checkout -q --detach FETCH_HEAD || exit 1 ;;
      unknown) echo 7; exit 1 ;;
      missing) echo null; exit 0 ;;
      unreadable) git config remote.origin.uploadpack false ;;
    esac
    echo 7 ;;
  *runs/*/cancel*) echo "cancel $4" >> "${base}/calls"; record cancel ;;
  *jobs/9/logs*)
    record log
    case "${ghLogs}, $*" in
      "refuses colours, "*--allow-escape-sequences*) ;;
      "refuses colours, "*) echo "the response contains terminal escape sequences" >&2; exit 1 ;;
      *--allow-escape-sequences*) echo "unknown flag: --allow-escape-sequences" >&2; exit 1 ;;
    esac
    cat "${base}/log" ;;
  *runs/7/jobs*)
    record jobs
    echo "gh upgrade available" >&2
    jq -r "$4" <<< '{"jobs":[{"name":"cargo failed","id":8},{"name":"cargo","id":9}]}'
    ;;
  *runs/7*)
    record status
    read -r status attempt < "${base}/answers"
    if [ -n "$status" ]; then sed -i.bak 1d "${base}/answers"; fi
    if [[ "$status" == HTTP/* ]]; then
      printf '%s %s\\r\\n\\r\\n' "$status" "$attempt"
      exit 1
    elif [[ "$status" == gh:* ]]; then
      echo "$status $attempt" >&2
      exit 1
    fi
    status=\${status:-completed} attempt=\${attempt:-1}
    while [ "$#" -gt 0 ]; do
      case "$1" in
        repos/*) endpoint=$1 ;;
        --jq) shift; filter=$1 ;;
        -i) include=1 ;;
        -H) shift; header=$1 ;;
      esac
      shift
    done
    tag="W/\\"$status-$attempt\\""
    used=$(<"${base}/used")
    if [[ "$endpoint" == */attempts/* && "$header" == "If-None-Match: $tag" ]]; then
      code="304 Not Modified"
    else
      code="200 OK"
      echo $((++used)) > "${base}/used"
    fi
    echo "$(<"${base}/clock") $endpoint $used\${header:+ $header}" >> "${base}/polls"
    if [ -n "$include" ]; then
      printf 'HTTP/2.0 %s\\r\\nEtag: %s\\r\\nX-Ratelimit-Used: %s\\r\\n\\r\\n' "$code" "$tag" "$used"
    fi
    [[ "$code" == 200* ]] || exit 1
    printf '{"status":"%s","run_attempt":%s}\\n' "$status" "$attempt" | jq -r "$filter" ;;
  *runs/*) echo "unknown run (HTTP 401)" ;;
esac
`,
    { mode: 0o755 },
  )
  // One status and optional attempt number per look, then completed.
  fs.writeFileSync(path.join(base, "answers"), answers.map((answer) => `${answer}\n`).join(""))
  fs.writeFileSync(path.join(base, "used"), "0")
  // Signal the launcher itself, not the shell running gh inside a command substitution. 5 seconds of
  // processor time (a guess, 2026-12-29) ends a loop that would otherwise hang the tests.
  const cargo = (args: string[], cwd = path.join(repo, "engine"), extra: NodeJS.ProcessEnv = {}) =>
    childProcess.spawnSync("/bin/bash", ["-c", 'ulimit -t 5; export LAUNCHER_PID=$$; exec "$@"', "bash", shim, ...args], {
      cwd,
      encoding: "utf8",
      env: {
        ...env, RUSTFLAGS: "", RUSTUP_TOOLCHAIN: "", CARGO_BUILD_TARGET: "", OURO_BUILD_COMMIT: "", ...extra,
        CARGO_HOME: base, PATH: `${bin}:${process.env.PATH}`, OURO_SIM_SEED: "42",
      },
    })
  const request = () => JSON.parse(fs.readFileSync(path.join(base, "request"), "utf8"))
  const calls = () => fs.readFileSync(path.join(base, "calls"), "utf8").trim().split("\n").filter(Boolean)
  const trace = () => fs.readFileSync(path.join(base, "trace"), "utf8").trim().split("\n").filter(Boolean)
  const ref = () => fs.readFileSync(path.join(base, "refs"), "utf8").trim()
  const api = () => fs.readFileSync(path.join(base, "api"), "utf8").trim().split("\n")
  return { base, bare, builds, repo, cargo, request, calls, ref, trace, api }
}

// Each test starts dozens of git processes, which a busy Mac runs slowly.
describe("engine/tools/cargo", { timeout: 60_000 }, () => {
  it.each([
    ["--remote-only", "test"],
    ["test"],
    ["t"],
    ["check"],
    ["c"],
    ["clippy"],
    ["--private", "--remote-only", "on-macos", "test"],
    ["on-windows", "check"],
    ["test", "--", "--manifest-path", "engine/Cargo.toml"],
    ["check", "--manifest-path-other=engine/Cargo.toml"],
  ])("refuses %j from a folder without a manifest before sending anything", (...args) => {
    const { base, bare, repo, cargo, calls } = setUp()
    const before = [git(bare, "count-objects"), git(repo, "status", "--porcelain")]
    const run = cargo(args, repo, { TMPDIR: base })
    expect(run.status, run.stderr).toBe(1)
    expect(run.stderr).toContain("Cargo.toml")
    expect(run.stderr).toContain(repo)
    expect(run.stderr).toContain("engine/")
    expect(run.stderr).toContain("Nothing sent")
    expect(run.stderr).not.toContain("cargo on-host")
    expect(calls()).toEqual([])
    expect(fs.existsSync(path.join(base, "api"))).toBe(false)
    expect(fs.readdirSync(base).some((name) => name.startsWith("cargo-run."))).toBe(false)
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
    expect([git(bare, "count-objects"), git(repo, "status", "--porcelain")]).toEqual(before)
  })

  it("names the invoking folder without suggesting an engine manifest that is absent", () => {
    const { base, repo, cargo } = setUp()
    fs.unlinkSync(path.join(repo, "engine/Cargo.toml"))
    const cwd = path.join(repo, "docs")
    fs.mkdirSync(cwd)
    const run = cargo(["--remote-only", "check"], cwd)
    expect(run.status).toBe(1)
    expect(run.stderr).toContain(cwd)
    expect(run.stderr).not.toContain("engine/")
    expect(fs.existsSync(path.join(base, "api"))).toBe(false)
  })

  it.each(["separate", "equals"])("refuses invalid %s explicit manifests before sending anything", (form) => {
    const { base, bare, repo, cargo, calls } = setUp()
    const before = [git(bare, "count-objects"), git(repo, "status", "--porcelain")]
    for (const manifest of ["missing/Cargo.toml", `${repo}/missing/Cargo.toml`, "src", ""]) {
      const options = form === "equals" ? [`--manifest-path=${manifest}`] : ["--manifest-path", manifest]
      const run = cargo(["--remote-only", "test", ...options])
      expect(run.status, run.stderr).toBe(1)
      expect(run.stderr).toContain("--manifest-path")
      expect(run.stderr).toContain("engine/")
      expect(run.stderr).toContain("Nothing sent")
    }
    if (form === "separate") {
      expect(cargo(["--remote-only", "test", "--manifest-path"]).status).toBe(1)
    }
    expect(calls()).toEqual([])
    expect(fs.existsSync(path.join(base, "api"))).toBe(false)
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
    expect([git(bare, "count-objects"), git(repo, "status", "--porcelain")]).toEqual(before)
  })

  it.each(["engine", "engine/src", "engine/crates/example"])("keeps manifest discovery from %s", (dir) => {
    const { repo, cargo, request } = setUp()
    fs.mkdirSync(path.join(repo, "engine/crates/example"), { recursive: true })
    fs.writeFileSync(path.join(repo, "engine/crates/example/Cargo.toml"), "[package]\nname = 'example'\nversion = '0.1.0'\n")
    const run = cargo(["--remote-only", "test", "--locked"], path.join(repo, dir))
    expect(run.status, run.stderr).toBe(0)
    expect(request().inputs).toMatchObject({ dir: `${dir}/`, args: '["test","--locked"]' })
  })

  it.each(["separate", "equals"])("keeps %s explicit manifest paths and options from the root", (form) => {
    const { repo, cargo, request } = setUp()
    fs.mkdirSync(path.join(repo, "engine/a crate"))
    fs.writeFileSync(path.join(repo, "engine/a crate/Cargo.toml"), "[workspace]\n")
    const manifest = `${repo}/engine/a crate/Cargo.toml`
    const options = form === "equals" ? [`--manifest-path=${manifest}`] : ["--manifest-path", manifest]
    const run = cargo(["--remote-only", "test", "--locked", "-p", "a crate", ...options, "--", "--nocapture"], repo)
    expect(run.status, run.stderr).toBe(0)
    expect(request().inputs.dir).toBe(".")
    expect(JSON.parse(request().inputs.args)).toEqual([
      "test", "--locked", "-p", "a crate",
      ...(form === "equals" ? ["--manifest-path=@root@/engine/a crate/Cargo.toml"] : ["--manifest-path", "@root@/engine/a crate/Cargo.toml"]),
      "--", "--nocapture",
    ])
  })

  it("rejects unknown packages and test targets before uploading", () => {
    const { base, bare, repo, cargo, calls } = setUp()
    writeMetadata(base)
    const before = [git(bare, "count-objects"), git(repo, "status", "--porcelain")]
    const badPackage = cargo(["--remote-only", "test", "-p", "missing"])
    expect(badPackage.status).toBe(1)
    expect(badPackage.stderr).toContain("Available packages: alpha, beta")
    const badTest = cargo(["--remote-only", "test", "-p", "alpha", "--test", "main"])
    expect(badTest.status).toBe(1)
    expect(badTest.stderr).toContain("Available test targets: alpha-test")
    const badAnywhere = cargo(["--remote-only", "test", "--workspace", "--test", "main"])
    expect(badAnywhere.status).toBe(1)
    expect(badAnywhere.stderr).toContain("Available test targets: alpha-test, beta-test")
    expect(calls()).toEqual([])
    expect(fs.existsSync(path.join(base, "api"))).toBe(false)
    expect([git(bare, "count-objects"), git(repo, "status", "--porcelain")]).toEqual(before)
  })

  it("forwards valid multiple selectors and ignores selectors after --", () => {
    const { base, cargo, request } = setUp()
    writeMetadata(base)
    const args = ["test", "-p", "alpha", "--package=beta", "--test=alpha-test", "--test", "beta-test", "--", "--test", "missing"]
    const run = cargo(["--remote-only", ...args])
    expect(run.status, run.stderr).toBe(0)
    expect(JSON.parse(request().inputs.args)).toEqual(args)
  })

  it.each([
    ["a pattern for the test", ["test", "--test", "alpha-*"]],
    ["a pattern for the package", ["test", "-p", "al*", "--test", "alpha-test"]],
    ["a dependency", ["check", "-p", "serde"]],
    ["a dependency beside a test", ["test", "-p", "serde", "--test", "anything"]],
    ["a version", ["check", "-p", "serde@1.0.0"]],
    ["a test outside the default members", ["test", "--test", "beta-test"]],
    ["a dependency the lock file doesn't have yet", ["check", "-p", "just-added"]],
    ["a package bundled with another flag", ["test", "-p", "alpha", "-qp", "beta", "--test", "beta-test"]],
    ["the whole workspace beside one package", ["test", "-p", "alpha", "--workspace", "--test", "beta-test"]],
  ])("leaves %s to cargo on the runner", (_, args) => {
    const { base, cargo, calls } = setUp()
    writeMetadata(base)
    const run = cargo(["--remote-only", ...args])
    expect(run.status, run.stderr).toBe(0)
    expect(calls()).toEqual(["dispatch"])
  })

  it.each(["unavailable", "invalid"])("sends the run when metadata is %s", (metadata) => {
    const { base, cargo, calls } = setUp()
    if (metadata === "invalid") fs.writeFileSync(path.join(base, "cargo-metadata"), "not json")
    expect(cargo(["--remote-only", "test", "-p", "missing", "--test", "missing"]).status).toBe(0)
    expect(calls()).toEqual(["dispatch"])
  })

  it.each([
    ["on-host", "test"],
    ["build", "--release"],
    ["test", "--no-run"],
    ["clippy", "--fix"],
    ["check", "--message-format=json"],
  ])("keeps local %j routing from a folder without a manifest", (...args) => {
    const { base, repo, cargo, calls } = setUp()
    expect(cargo(args, repo).status).toBe(0)
    expect(calls()).toEqual(["local"])
    expect(fs.existsSync(path.join(base, "api"))).toBe(false)
  })

  it("explains the cost and privacy choice in the engine README", () => {
    const readme = fs.readFileSync(path.resolve(__dirname, "../../../engine/README.md"), "utf8")
    expect(readme).toContain("Public runs on standard GitHub-hosted runners are free.")
    expect(readme).toContain("Private runs use the plan's included compute, then charges go to the account owner.")
    expect(readme).toContain("Use `--private` only for code that must not be public yet, such as an unpublished security fix")
  })

  it.each([
    { privateBuild: false, flags: [] },
    { privateBuild: false, flags: ["--remote-only", "on-macos"] },
    { privateBuild: true, flags: ["--private"] },
    { privateBuild: true, flags: ["--remote-only", "--private", "on-macos"] },
  ])("explains cost and privacy before pushing without changing the choice: $flags", ({ privateBuild, flags }) => {
    const { bare, builds, repo, cargo, request, calls, api } = setUp({ privateBuild, code: 101 })
    const publicUrl = "https://github.com/ourostack/ouroboros.git"
    git(repo, "remote", "set-url", "origin", publicUrl)
    git(repo, "config", "--add", `url.${bare}.insteadOf`, publicUrl)
    fs.writeFileSync(path.join(repo, ".git/hooks/pre-push"), "#!/bin/bash\necho pushing >&2\n", { mode: 0o755 })

    const run = cargo([...flags, "test", "-p", "a crate"])
    expect(run.status, run.stderr).toBe(101)
    const [notice, pushed] = run.stderr.split("pushing")
    expect(pushed).toBeDefined()
    expect(notice).toContain("Public runs on standard GitHub-hosted runners are free.")
    expect(notice).toContain("Private runs use the plan's included compute, then charges go to the account owner.")
    expect(notice).toContain("Use --private only for code that must not be public yet, such as an unpublished security fix.")
    expect(notice).toContain(`${privateBuild ? "private" : "public"} repository ourostack/ouroboros`)
    if (privateBuild) {
      expect(notice).not.toContain("For a private run next time:")
    } else {
      expect(notice).toContain(`For a private run next time: cargo --private ${flags.length ? "--remote-only on-macos " : ""}test -p a\\ crate`)
    }
    expect(calls()).toEqual(["dispatch"])
    expect(api()[0]).toContain(`repos/${privateBuild ? privateRepo : "ourostack/ouroboros"}`)
    expect(request().inputs).toMatchObject({
      args: '["test","-p","a crate"]',
      os: flags.includes("on-macos") ? "macos-latest" : "ubuntu-latest",
      dir: "engine/",
    })
    expect(run.stdout).toBe(`error at ${repo}/engine/src/lib.rs\n`)
    expect(git(privateBuild ? builds : bare, "for-each-ref", "refs/run")).toBe("")
    if (privateBuild) expect(fs.existsSync(path.join(bare, "received"))).toBe(false)
  })

  it("warns before pushing that anyone can still read a public commit after cleanup", () => {
    const { bare, repo, cargo } = setUp()
    const publicUrl = "https://github.com/ourostack/ouroboros.git"
    git(repo, "remote", "set-url", "origin", publicUrl)
    git(repo, "config", "--add", `url.${bare}.insteadOf`, publicUrl)
    fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "edited\n")
    fs.writeFileSync(path.join(repo, ".git/hooks/pre-push"), "#!/bin/bash\necho pushing >&2\n", { mode: 0o755 })

    const run = cargo(["check", "-p", "a crate"])
    expect(run.status, run.stderr).toBe(0)
    const [notice, pushed] = run.stderr.split("pushing")
    expect(pushed).toBeDefined()
    expect(notice).toContain("uncommitted changes")
    expect(notice).toContain("public repository ourostack/ouroboros")
    expect(notice).toMatch(/anyone can still read the commit after/i)
    expect(notice).toContain("cargo --private check -p a\\ crate")
    expect(run.stdout).toBe(`error at ${repo}/engine/src/lib.rs\n`)
  })

  it.each([
    "git@github.com:",
    "github.com:",
    "git+ssh://git@github.com/",
    "https://github.com:443/",
    "ssh://git@ssh.github.com:443/",
  ])("names the GitHub repository Git resolves through %s before trying the public push", (prefix) => {
    const { repo, cargo, calls } = setUp()
    git(repo, "remote", "set-url", "origin", "gh:ourostack/ouroboros.git")
    git(repo, "config", `url.${prefix}.insteadOf`, "gh:")
    // Only file transports are allowed, so the push cannot connect.
    const run = cargo(["check"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("public repository ourostack/ouroboros")
    expect(run.stderr).toContain("cargo --private check")
    expect(calls()).toEqual([])
  })

  it("checks out the private worktree and reads the result without sending anything to origin", () => {
    const { base, bare, builds, repo, cargo, request, api } = setUp({ privateBuild: true, dispatch: "checkout", code: 101 })
    git(repo, "config", `url.${bare}.pushInsteadOf`, privateUrl)
    const before = [git(bare, "show-ref"), git(bare, "count-objects"), git(repo, "remote", "-v")]
    // Reproduce a same-size edit within Git's index timestamp resolution.
    const source = path.join(repo, "engine/src/lib.rs")
    git(repo, "config", "core.checkStat", "minimal")
    git(repo, "config", "core.trustctime", "false")
    const when = new Date("2026-01-01T00:00:00Z")
    fs.writeFileSync(source, "staged\n")
    fs.utimesSync(source, when, when)
    git(repo, "add", "engine/src/lib.rs")
    fs.utimesSync(path.join(repo, ".git/index"), when, when)
    fs.writeFileSync(source, "edited\n")
    fs.utimesSync(source, when, when)
    // Another Git command can refresh the source index as soon as the copy finishes.
    fs.writeFileSync(path.join(base, "bin/cp"), `#!/bin/bash
/bin/cp "$@" && touch "${repo}/.git/index"
`, { mode: 0o755 })
    fs.writeFileSync(path.join(repo, "engine/src/new.rs"), "new\n")
    const run = cargo(["--private", "test", "--", "--private"], undefined, { GH_HOST: "example.org" })
    expect(run.status, run.stderr).toBe(101)
    expect(run.stdout).toBe(`error at ${repo}/engine/src/lib.rs\n`)
    expect(run.stderr).toContain(`private repository ${privateRepo}`)
    expect(run.stderr).toContain(`https://github.com/${privateRepo}/actions/runs/7`)
    expect(run.stderr).toContain("cargo --private on-macos test")
    expect(request().inputs).toMatchObject({ args: '["test","--","--private"]', os: "ubuntu-latest", dir: "engine/", "sim-seed": "42" })
    expect(git(path.join(base, "runner"), "rev-parse", "HEAD")).toBe(request().inputs.sha)
    expect(git(builds, "show", `${request().inputs.sha}:engine/src/lib.rs`)).toBe("edited")
    expect(git(builds, "show", `${request().inputs.sha}:engine/src/new.rs`)).toBe("new")
    checkOwner(builds, fs.readFileSync(path.join(builds, "received"), "utf8").trim(), request().inputs.sha)
    expect(git(builds, "for-each-ref", "refs/run")).toBe("")
    expect(api().map((call) => call.match(/^github\.com api .*?(repos\/\S+)/)?.[1])).toEqual([
      `repos/${privateRepo}`,
      `repos/${privateRepo}/actions/workflows/cargo-off-host.yml/dispatches`,
      `repos/${privateRepo}/actions/runs/7`,
      `repos/${privateRepo}/actions/runs/7/jobs`,
      `repos/${privateRepo}/actions/jobs/9/logs`,
    ])
    expect(fs.readFileSync(path.join(base, "transfers"), "utf8")).not.toMatch(/\borigin\b/)
    expect(fs.existsSync(path.join(bare, "received"))).toBe(false)
    expect([git(bare, "show-ref"), git(bare, "count-objects"), git(repo, "remote", "-v")]).toEqual(before)
  })

  it("keeps bounded dispatch, cancellation and cleanup private with --remote-only", () => {
    const { base, bare, builds, cargo, request, calls, api } = setUp({ privateBuild: true, answers: ["queued"] })
    fs.writeFileSync(path.join(base, "bin/sleep"), '#!/bin/bash\nkill -TERM "$PPID"\n')
    const run = cargo(["--remote-only", "--private", "on-windows", "check"])
    expect(run.status, run.stderr).toBe(130)
    expect(request().inputs).toMatchObject({ args: '["check"]', os: "windows-latest" })
    expect(calls()).toEqual(["dispatch", `cancel repos/${privateRepo}/actions/runs/7/cancel`])
    for (const call of api()) expect(call).toContain(`repos/${privateRepo}`)
    expect(git(builds, "for-each-ref", "refs/run")).toBe("")
    expect(fs.existsSync(path.join(bare, "received"))).toBe(false)
  })

  it.each([
    { full_name: privateRepo, visibility: "public", fork: false },
    { full_name: "acme/widgets", visibility: "private", fork: false },
    { full_name: privateRepo, visibility: "private", fork: true },
    {},
  ])("does not upload or fall back when GitHub cannot confirm the private destination: %j", (metadata) => {
    const { base, cargo, calls } = setUp({ privateBuild: true })
    fs.writeFileSync(path.join(base, "metadata"), JSON.stringify(metadata))
    const run = cargo(["--private", "--remote-only", "check"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain(privateRepo)
    expect(calls()).toEqual([])
    expect(fs.existsSync(path.join(base, "transfers"))).toBe(false)
  })

  it("does not upload when Git redirects the private URL to origin", () => {
    const { base, bare, cargo, calls, repo } = setUp({ privateBuild: true })
    git(repo, "config", "--add", `url.${bare}.insteadOf`, privateUrl)
    const run = cargo(["--private", "check"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain(privateRepo)
    expect(run.stderr).toContain("Nothing sent")
    expect(run.stderr).not.toContain("git ls-remote")
    expect(calls()).toEqual([])
    expect(fs.existsSync(path.join(base, "transfers"))).toBe(false)
  })

  it("never publishes a misplaced private request and leaves local runs alone", () => {
    const { base, cargo, calls } = setUp()
    const misplaced = cargo(["test", "--private"])
    expect(misplaced.status).toBe(1)
    expect(misplaced.stderr).toContain("Put --private before test")
    expect(cargo(["--private", "on-host", "check"]).stdout).toBe("on this Mac: check\n")
    expect(cargo(["--private", "--remote-only", "test", "--no-run"]).status).toBe(1)
    expect(calls()).toEqual(["local"])
    expect(fs.existsSync(path.join(base, "api"))).toBe(false)
  })

  it("never invokes local Cargo when --remote-only cannot use the runner", () => {
    const { base, cargo, calls } = setUp({ workflowOnMain: false })
    for (const run of [
      cargo(["--remote-only", "check"], base),
      cargo(["--remote-only", "test"]),
      cargo(["--remote-only", "on-macos", "clippy"], undefined, { RUSTFLAGS: "-D warnings" }),
      cargo(["--remote-only", "test", "--no-run"]),
      cargo(["--remote-only", "on-host", "check"]),
      cargo(["--remote-only", "build"]),
    ]) {
      expect(run.status, run.stdout).toBe(1)
      expect(run.stderr).toContain("--remote-only")
      expect(run.stderr).not.toContain("cargo on-host")
    }
    expect(calls()).toEqual([])
  })

  it("refuses a remote-only request before pushing to an unsupported origin", () => {
    const { repo, bare, cargo, calls } = setUp()
    git(repo, "remote", "set-url", "origin", bare)
    const run = cargo(["--remote-only", "check"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("GitHub repository")
    expect(calls()).toEqual([])
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
  })

  it("spaces remote-only checks five minutes apart and returns the runner's output and exit code", () => {
    const { cargo, calls, request, trace, repo } = setUp({ answers: ["gh: Not Found (HTTP 404)", "in_progress"], code: 101, ghLogs: "is older" })
    const run = cargo(["--remote-only", "on-macos", "test", "--", "--help"])
    expect(run.status, run.stderr).toBe(101)
    expect(run.stdout).toBe(`error at ${repo}/engine/src/lib.rs\n`)
    expect(request().inputs).toMatchObject({ os: "macos-latest", args: '["test","--","--help"]' })
    expect(calls()).toEqual(["dispatch"])
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "status 300 30", "status 600 30", "jobs 600 30", "log 600 30", "log 600 30"])
  })

  it.each(["dispatch", "status", "jobs", "log"])("stops remote-only API calls after a quota refusal at %s", (stage) => {
    const { base, bare, calls, cargo, trace } = setUp()
    fs.writeFileSync(path.join(base, `${stage}.error`), stage === "status" ? "gh: API rate limit exceeded (HTTP 403)" : "gh: Too Many Requests (HTTP 429)")
    const run = cargo(["--remote-only", "check"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain(stage === "status" ? "HTTP 403" : "HTTP 429")
    expect(run.stderr).toContain(stage === "dispatch" ? "may have started" : "actions/runs/7")
    if (stage === "status") expect(run.stderr).toContain("may still be running")
    expect(calls()).toEqual(["dispatch"])
    const stages = ["dispatch", "status", "jobs", "log"]
    expect(trace().map((line) => line.split(" ")[0])).toEqual(stages.slice(0, stages.indexOf(stage) + 1))
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
  })

  it("leaves a remote-only dispatch with a partial reply unresolved, without retry or cancellation", () => {
    const { base, bare, cargo, calls, trace } = setUp()
    fs.writeFileSync(path.join(base, "dispatch.stall"), "7")
    const run = cargo(["--remote-only", "test"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("may have started")
    expect(calls()).toEqual(["dispatch"])
    expect(trace()).toEqual(["dispatch 0 30"])
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
  })

  it("bounds unanswered status checks, tries cancellation once and leaves a competing ref alone", () => {
    const { base, bare, cargo, calls, trace, ref } = setUp({ answers: Array(10).fill("gh: temporary-error"), dispatch: "move" })
    fs.writeFileSync(path.join(base, "cancel.stall"), "")
    const run = cargo(["--remote-only", "test"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("timed out")
    expect(run.stderr).toContain("couldn't confirm cancellation")
    expect(run.stderr).toContain(ref())
    expect(git(bare, "rev-parse", ref())).toBe(git(bare, "rev-parse", "main"))
    expect(calls()).toEqual(["dispatch", "cancel repos/acme/widgets/actions/runs/7/cancel"])
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "status 300 30", "status 600 30", "status 900 30", "cancel 900 30"])
  })

  it("does not trust a partial remote-only status or retry a refused cancellation", () => {
    const { base, cargo, trace } = setUp()
    fs.writeFileSync(path.join(base, "status.stall"), "completed")
    fs.writeFileSync(path.join(base, "cancel.error"), "gh: Too Many Requests (HTTP 429)")
    const run = cargo(["--remote-only", "check"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("timed out")
    expect(run.stderr).toContain("may still be running")
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "status 330 30", "status 660 30", "status 990 30", "cancel 1020 30"])
  })

  it("does not cancel a waiting run over one stalled status reply", () => {
    const { base, cargo, calls, trace } = setUp({ answers: ["queued"] })
    // The first look stalls, and GitHub answers again from the second.
    fs.writeFileSync(path.join(base, "status.error"), "partial")
    fs.writeFileSync(path.join(base, "status.timeout"), "137")
    const run = cargo(["--remote-only", "test"])
    expect(run.status, run.stderr).toBe(0)
    expect(calls()).toEqual(["dispatch"])
    expect(trace().slice(0, 4)).toEqual(["dispatch 0 30", "status 0 30", "status 330 30", "status 630 30"])
  })

  it.each([[403, 124], [429, 137]])("honors HTTP %i even when the remote-only status call exits %i", (http, exit) => {
    const { base, bare, cargo, trace } = setUp()
    fs.writeFileSync(path.join(base, "status.error"), `gh: refused (HTTP ${http})`)
    fs.writeFileSync(path.join(base, "status.timeout"), String(exit))
    const run = cargo(["--remote-only", "check"])
    expect(run.status).toBe(1)
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30"])
    expect(run.stderr).toContain(`HTTP ${http}`)
    expect(run.stderr).toContain("may still be running")
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
  })

  it.each([403, 429, 502])("classifies HTTP %i before handling TERM during a remote-only status call", (http) => {
    const { base, bare, cargo, trace } = setUp()
    fs.writeFileSync(path.join(base, "status.error"), `gh: error (HTTP ${http})`)
    fs.writeFileSync(path.join(base, "status.term"), "")
    const run = cargo(["--remote-only", "check"])
    expect(run.status).toBe(130)
    if (http === 502) {
      expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "cancel 0 30"])
    } else {
      expect(trace()).toEqual(["dispatch 0 30", "status 0 30"])
      expect(run.stderr).toContain(`HTTP ${http}`)
      expect(run.stderr).toContain("may still be running")
    }
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
  })

  it("never treats a truncated remote-only log as success or retries it as a flag error", () => {
    const { base, cargo, calls, trace } = setUp()
    fs.copyFileSync(path.join(base, "log"), path.join(base, "log.stall"))
    const run = cargo(["--remote-only", "check"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("timed out")
    expect(run.stdout).toBe("")
    expect(calls()).toEqual(["dispatch"])
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "jobs 0 30", "log 0 30"])
  })

  it("bounds remote-only log retrieval across slow jobs, delayed logs and retries", () => {
    const { base, cargo, trace, calls } = setUp()
    fs.writeFileSync(path.join(base, "jobs.delay"), "29")
    fs.writeFileSync(path.join(base, "log.delay"), "25")
    fs.writeFileSync(path.join(base, "log.error"), "gh: Not Found (HTTP 404)")
    const run = cargo(["--remote-only", "test"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("timed out")
    expect(calls()).toEqual(["dispatch"])
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "jobs 0 30", "log 29 30", "log 59 1"])
  })

  it("continues after waking late while the run is queued", () => {
    const { base, cargo, trace } = setUp({ answers: ["queued"] })
    fs.writeFileSync(path.join(base, "bin/sleep"), `#!/bin/bash\necho 1800 > "${base}/clock"\n`)
    const run = cargo(["--remote-only", "test"])
    expect(run.status, run.stderr).toBe(0)
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "status 1800 30", "jobs 1800 30", "log 1800 30"])
  })

  it("waits 40 minutes for a runner and then for the tests to pass", () => {
    const { cargo, calls, trace } = setUp({ answers: [...Array(8).fill("queued"), "in_progress"] })
    const run = cargo(["--remote-only", "test"])
    expect(run.status, run.stderr).toBe(0)
    expect(calls()).toEqual(["dispatch"])
    expect(trace()).toEqual([
      "dispatch 0 30", ...Array.from({ length: 10 }, (_, i) => `status ${i * 300} 30`),
      "jobs 2700 30", "log 2700 30",
    ])
  })

  it.each(["waiting", "pending", "requested"])("keeps waiting through the %s status", (status) => {
    const { cargo, calls } = setUp({ answers: Array(5).fill(status) })
    expect(cargo(["--remote-only", "test"]).status).toBe(0)
    expect(calls()).toEqual(["dispatch"])
  })

  it("resets the unanswered-check limit after an active status", () => {
    const { cargo, calls } = setUp({ answers: [
      ...Array(3).fill("gh: temporary-error"), "queued", ...Array(3).fill("gh: temporary-error"), "in_progress",
    ] })
    expect(cargo(["--remote-only", "test"]).status).toBe(0)
    expect(calls()).toEqual(["dispatch"])
  })

  it("accepts a remote-only success even when its test output mentions a quota failure", () => {
    const { base, cargo, calls } = setUp()
    const log = path.join(base, "log")
    fs.writeFileSync(log, fs.readFileSync(log, "utf8").replace("error at", "HTTP 429 rate limit test passed at"))
    const run = cargo(["--remote-only", "test"])
    expect(run.status, run.stderr).toBe(0)
    expect(run.stdout).toContain("rate limit test passed")
    expect(run.stderr).toContain("cargo --remote-only on-macos test")
    expect(calls()).toEqual(["dispatch"])
  })

  it.each(["same commit", "ancestor"])("refuses an existing run at the %s before dispatch", (tip) => {
    const { base, bare, repo, cargo, calls, ref } = setUp()
    if (tip === "ancestor") fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "edited\n")
    // Seed the name before receive-pack advertises refs, when Git would accept a no-op or fast-forward.
    git(repo, "config", "remote.origin.receivepack", `for scratch in "${base}"/cargo-run.*; do
  test -f "$scratch/index" || exit 1
  ref="refs/run/\${scratch##*/}"
  echo "$ref" > "${base}/refs"
  git --git-dir="${bare}" update-ref "$ref" refs/heads/main || exit 1
done
git receive-pack`)
    const run = cargo(["check"], undefined, { TMPDIR: base })
    expect(run.status).toBe(1)
    expect(calls()).toEqual([])
    expect(git(bare, "for-each-ref", "--format=%(refname) %(objectname)", "refs/run")).toBe(`${ref()} ${git(repo, "rev-parse", "HEAD")}`)
    expect(run.stderr).toContain(ref())
  })

  it("leaves a competing run's ref alone when it wins creation, even for the same commit", () => {
    const { base, bare, repo, cargo, calls, ref } = setUp()
    fs.writeFileSync(path.join(repo, ".git/hooks/pre-push"), `#!/bin/bash
read -r src new ref old || exit 1
if [ "$src" != "(delete)" ]; then
  echo "$ref" > "${base}/refs"
  git --git-dir="${bare}" update-ref "$ref" refs/heads/main
fi
`, { mode: 0o755 })
    const run = cargo(["check"])
    expect(run.status).toBe(1)
    expect(calls()).toEqual([])
    expect(git(bare, "for-each-ref", "--format=%(refname) %(objectname)", "refs/run")).toBe(`${ref()} ${git(repo, "rev-parse", "HEAD")}`)
    expect(run.stderr).toContain(ref())
  })

  it("stops after one refused owner commit without dispatching or running locally", () => {
    const { bare, cargo, calls } = setUp()
    fs.writeFileSync(path.join(bare, "hooks/update"), `#!/bin/bash
git cat-file -t "$3" >> attempts
exit 1
`, { mode: 0o755 })
    const run = cargo(["--remote-only", "check"])
    expect(run.status).toBe(1)
    expect(fs.readFileSync(path.join(bare, "attempts"), "utf8")).toBe("commit\n")
    expect(run.stderr).toContain("Nothing dispatched")
    expect(calls()).toEqual([])
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
  })

  it.each(["visible", "unreadable"])("keeps an accepted ref after an uncertain push when origin is %s", (result) => {
    const { bare, repo, cargo, calls } = setUp()
    if (result === "unreadable") git(repo, "config", "remote.origin.uploadpack", "false")
    git(repo, "config", "remote.origin.receivepack", `git receive-pack "${bare}"; exit 1; :`)
    const run = cargo(["--remote-only", "check"])
    const ref = git(bare, "for-each-ref", "--format=%(refname)", "refs/run")
    expect(run.status).toBe(1)
    expect(calls()).toEqual([])
    expect(ref).toContain("refs/run/")
    checkOwner(bare, git(bare, "rev-parse", ref), git(repo, "rev-parse", "HEAD"))
    expect(run.stderr).toContain(result === "unreadable" ? `couldn't verify ${ref}` : `origin still has ${ref}`)
  })

  it("refuses to send a single run to multiple push destinations", () => {
    const { bare, repo, cargo, calls } = setUp()
    git(repo, "config", "--add", "remote.origin.pushurl", bare)
    git(repo, "config", "--add", "remote.origin.pushurl", bare)
    const run = cargo(["check"])
    expect(run.status).toBe(1)
    expect(calls()).toEqual([])
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
    expect(run.stderr).toContain("single repository")
  })

  it("keeps a moved ref and reports its name and actual tip", () => {
    const { bare, repo, cargo, calls, ref } = setUp({ dispatch: "move" })
    fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "edited\n")
    const run = cargo(["check"])
    expect(calls()).toEqual(["dispatch"])
    const main = git(repo, "rev-parse", "HEAD")
    expect(git(bare, "for-each-ref", "--format=%(objectname)", "refs/run")).toBe(main)
    expect(run.stderr).toContain(ref())
    expect(run.stderr).toContain(main)
    expect(run.status).toBe(1)
  })

  it("keeps a name recreated after dispatch by another run of the very same commit in the same second", () => {
    const { base, bare, repo, cargo, calls, request, ref } = setUp({ dispatch: "replace" })
    requireCommitTips(bare)
    const sameSecond = { GIT_AUTHOR_DATE: "1700000000 +0000", GIT_COMMITTER_DATE: "1700000000 +0000" }
    const source = git(repo, "rev-parse", "HEAD")
    const first = cargo(["--remote-only", "check"], undefined, sameSecond)
    expect(first.status, first.stderr).toBe(0)
    expect(request().inputs.sha).toBe(source)
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")

    const run = cargo(["--remote-only", "check"], undefined, sameSecond)
    const [replacement, original] = fs.readFileSync(path.join(base, "owners"), "utf8").trim().split("\n")
    expect(calls()).toEqual(["dispatch", "dispatch"])
    expect(request().inputs.sha).toBe(source)
    expect(git(bare, "for-each-ref", "--format=%(refname) %(objectname)", "refs/run")).toBe(`${ref()} ${replacement}`)
    expect(original === replacement).toBe(false)
    for (const tip of [original, replacement]) checkOwner(bare, tip, source)
    expect(run.status).toBe(1)
    expect(run.stderr).toContain(replacement)
    expect(run.stderr).toContain(original)
  })

  it("does not delete a ref that moves after Git advertises it for cleanup", () => {
    const { bare, repo, cargo, calls, ref } = setUp({ code: 101 })
    fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "edited\n")
    fs.writeFileSync(path.join(repo, ".git/hooks/pre-push"), `#!/bin/bash
read -r src new ref old || exit 1
if [ "$src" = "(delete)" ]; then
  git --git-dir="${bare}" update-ref "$ref" refs/heads/main "$old"
fi
`, { mode: 0o755 })
    const run = cargo(["test"])
    expect(calls()).toEqual(["dispatch"])
    expect(run.status).toBe(101)
    expect(git(bare, "rev-parse", ref())).toBe(git(repo, "rev-parse", "HEAD"))
    expect(run.stderr).toContain(ref())
  })

  it("reports a rejected deletion without masking cargo's failure", () => {
    const { bare, cargo, calls, ref } = setUp({ code: 101 })
    fs.writeFileSync(path.join(bare, "hooks/update"), '#!/bin/bash\n[[ "$3" =~ [^0] ]]\n', { mode: 0o755 })
    const run = cargo(["test"])
    expect(run.status).toBe(101)
    expect(calls()).toEqual(["dispatch"])
    expect(git(bare, "for-each-ref", "--format=%(refname)", "refs/run")).toBe(ref())
    expect(run.stderr).toContain(ref())
  })

  it("reports an unreadable cleanup result even if the ref was deleted", () => {
    const { bare, cargo, calls, ref } = setUp({ dispatch: "unreadable" })
    const run = cargo(["check"])
    expect(calls()).toEqual(["dispatch"])
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
    expect(run.status).toBe(1)
    expect(run.stderr).toContain(ref())
  })

  it.each(["unknown", "missing"])("neither retries nor cancels when the dispatch result is %s", (dispatch) => {
    const { bare, cargo, calls } = setUp({ dispatch })
    const run = cargo(["check"])
    expect(run.status).toBe(1)
    expect(calls()).toEqual(["dispatch"])
    expect(git(bare, "for-each-ref", "refs/run")).toBe("")
    expect(run.stderr).toContain("may have started")
  })

  it("cancels the active run on interruption and removes only its own ref", () => {
    const { base, bare, cargo, calls } = setUp({ answers: ["queued"] })
    git(bare, "update-ref", "refs/run/other", "refs/heads/main")
    fs.writeFileSync(path.join(base, "bin/sleep"), '#!/bin/bash\nkill -TERM "$PPID"\n')
    const run = cargo(["check"])
    expect(run.status).toBe(130)
    expect(calls()).toEqual(["dispatch", "cancel repos/acme/widgets/actions/runs/7/cancel"])
    expect(git(bare, "for-each-ref", "--format=%(refname)", "refs/run")).toBe("refs/run/other")
  })

  it("interrupts a blocked remote-only sleep on TERM to the launcher alone and reaps the child", () => {
    const { base, bare, cargo, trace } = setUp({ answers: ["queued"] })
    const other = git(bare, "rev-parse", "refs/heads/main")
    git(bare, "update-ref", "refs/run/other", other)
    // 60 s: a guess, far longer than a busy machine holds up the signal. Only a launcher that ignores it waits this long.
    const watchdogMs = 60_000
    fs.writeFileSync(path.join(base, "bin/sleep"), `#!/usr/bin/env node
const fs = require("node:fs")
fs.writeFileSync("${base}/sleeper", String(process.pid))
process.kill(process.ppid, "SIGTERM")
setTimeout(() => {
  fs.writeFileSync("${base}/overslept", "")
  process.exit(1)
}, ${watchdogMs})
`)
    const run = cargo(["--remote-only", "check"])
    const pid = Number(fs.readFileSync(path.join(base, "sleeper"), "utf8"))
    expect(fs.existsSync(path.join(base, "overslept"))).toBe(false)
    expect(() => process.kill(pid, 0)).toThrow(expect.objectContaining({ code: "ESRCH" }))
    expect(run.status).toBe(130)
    expect(trace()).toEqual(["dispatch 0 30", "status 0 30", "cancel 0 30"])
    expect(git(bare, "for-each-ref", "--format=%(refname) %(objectname)", "refs/run")).toBe(`refs/run/other ${other}`)
  })

  it("checks out uncommitted files through a commit-only remote and leaves the branch and index alone", () => {
    const { base, bare, repo, cargo, request } = setUp({ code: 101, dispatch: "checkout" })
    requireCommitTips(bare)
    fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "staged\n")
    git(repo, "add", "engine/src/lib.rs")
    fs.writeFileSync(path.join(repo, "engine/src/lib.rs"), "edited\n")
    fs.writeFileSync(path.join(repo, "engine/src/new.rs"), "new\n")
    fs.writeFileSync(path.join(repo, "private-notes.txt"), "not engine code\n")
    const before = [git(repo, "status", "--porcelain"), git(repo, "rev-parse", "HEAD")]

    const run = cargo(["--remote-only", "test", "-p", "a crate", "--manifest-path", `${repo}/engine/Cargo.toml`])

    expect(run.status, run.stderr).toBe(101)
    expect(run.stdout).toBe(`error at ${repo}/engine/src/lib.rs\n`)
    expect(run.stderr).toContain("src/new.rs")
    expect(run.stderr).toContain("https://github.com/acme/widgets/actions/runs/7")
    const { inputs } = request()
    checkOwner(bare, fs.readFileSync(path.join(bare, "received"), "utf8").trim(), inputs.sha)
    expect(git(bare, "show", "-s", "--format=%P", inputs.sha)).toBe(before[1])
    expect(git(path.join(base, "runner"), "rev-parse", "HEAD")).toBe(inputs.sha)
    expect(git(bare, "cat-file", "-t", inputs.sha)).toBe("commit")
    expect(JSON.parse(inputs.args)).toEqual(["test", "-p", "a crate", "--manifest-path", "@root@/engine/Cargo.toml"])
    expect(inputs).toMatchObject({ os: "ubuntu-latest", dir: "engine/", "sim-seed": "42" })
    expect(git(bare, "show", `${inputs.sha}:engine/src/lib.rs`)).toBe("edited")
    expect(git(bare, "ls-tree", "-r", "--name-only", inputs.sha)).toContain("engine/src/new.rs")
    expect(git(bare, "ls-tree", "-r", "--name-only", inputs.sha)).not.toContain("private-notes")
    expect([git(repo, "status", "--porcelain"), git(repo, "rev-parse", "HEAD")]).toEqual(before)
    expect(git(repo, "show", ":engine/src/lib.rs")).toBe("staged")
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

  it("checks every ten seconds but spends quota only on changes and confirmation of the latest attempt", () => {
    const { base, cargo, trace, repo } = setUp({
      answers: ["queued", "queued", "queued", "in_progress", ...Array(6).fill("in_progress"), "completed", "queued 2", "queued 2", "queued 2", "completed 2", "completed 2"],
      code: 101,
    })
    const run = cargo(["test"])
    expect(run.status, run.stderr).toBe(101)
    expect(run.stdout).toBe(`error at ${repo}/engine/src/lib.rs\n`)
    const url = "repos/acme/widgets/actions/runs/7"
    const polls = fs.readFileSync(path.join(base, "polls"), "utf8").trim().split("\n")
    expect(polls).toEqual([
      `0 ${url} 1`,
      `10 ${url}/attempts/1 2`,
      `20 ${url}/attempts/1 2 If-None-Match: W/"queued-1"`,
      `30 ${url}/attempts/1 3 If-None-Match: W/"queued-1"`,
      ...[40, 50, 60, 70, 80, 90].map((time) => `${time} ${url}/attempts/1 3 If-None-Match: W/"in_progress-1"`),
      `100 ${url}/attempts/1 4 If-None-Match: W/"in_progress-1"`,
      `100 ${url} 5`,
      `110 ${url}/attempts/2 6`,
      `120 ${url}/attempts/2 6 If-None-Match: W/"queued-2"`,
      `130 ${url}/attempts/2 7 If-None-Match: W/"queued-2"`,
      `130 ${url} 8`,
    ])
    expect(trace().slice(-2)).toEqual(["jobs 130 unbounded", "log 130 unbounded"])
  })

  it("retries the run itself if GitHub drops the completion check", () => {
    const { base, cargo, trace } = setUp({ answers: ["in_progress 3", "in_progress 3", "completed 3", "gh: Bad Gateway (HTTP 502)", "completed 3"] })
    const run = cargo(["check"])
    expect(run.status, run.stderr).toBe(0)
    expect(fs.readFileSync(path.join(base, "polls"), "utf8").trim().split("\n").at(-1)).toBe("30 repos/acme/widgets/actions/runs/7 4")
    expect(trace().slice(-2)).toEqual(["jobs 30 unbounded", "log 30 unbounded"])
  })

  it("waits for a run GitHub doesn't show yet", () => {
    expect(setUp({ answers: ["gh: Not Found (HTTP 404)", "queued"] }).cargo(["test"]).status).toBe(0)
  })

  it.each(["401 Unauthorized", "404 Not Found"])("stops when an attempt returns HTTP %s", (error) => {
    const { cargo, calls } = setUp({ answers: ["queued", `HTTP/2.0 ${error}`] })
    const run = cargo(["test"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain(`can't follow https://github.com/acme/widgets/actions/runs/7: HTTP ${error.slice(0, 3)}`)
    expect(calls()).toEqual(["dispatch", "cancel repos/acme/widgets/actions/runs/7/cancel"])
  })

  it.each(["refuses colours", "is older"])("reads the runner's output with a gh that %s", (ghLogs) => {
    const run = setUp({ code: 101, ghLogs }).cargo(["test"])
    expect(run.status).toBe(101)
    expect(run.stdout).toContain("error at ")
  })

  it.each(["at", "inside"])("ends with cargo's output and exit code from a checkout %s the runner's own path", (where) => {
    const { base, repo, cargo } = setUp({ code: 101 })
    const far = where === "inside" ? path.dirname(repo) : repo
    const log = fs.readFileSync(path.join(base, "log"), "utf8").replaceAll("/home/runner/work/w/w", far)
    fs.writeFileSync(path.join(base, "log"), log.replace("error at", `${far}/a and`))
    const run = cargo(["test"])
    expect(run.stdout).toBe(`${repo}/a and ${repo}/engine/src/lib.rs\n`)
    expect(run.status).toBe(101)
  })

  // A whole suite on a Mac that many agents share slows all of them down, and GitHub can still run it.
  it("says so, and how to send it again, when the runner stops early", () => {
    const run = setUp({ finishes: false }).cargo(["test"])
    expect(run.status).toBe(1)
    expect(run.stderr).toContain("the runner stopped before cargo finished")
    expect(run.stderr).toContain("To run it on GitHub again, use the same command.\n")
    expect(run.stderr).not.toContain("cargo on-host")
  })

  it.each([0, 101])("records cargo's exit code %i and leaves the launcher marker intact", (code) => {
    const workflow = fs.readFileSync(path.resolve(__dirname, "../../../.github/workflows/cargo-off-host.yml"), "utf8")
    const stepStart = workflow.indexOf("        run: |", workflow.indexOf("      - name: cargo\n"))
    const stepEnd = workflow.indexOf("\n  cargo-failed:", stepStart)
    const step = workflow.slice(stepStart + "        run: |\n".length, stepEnd)
    const { base } = setUp()
    fs.writeFileSync(path.join(base, "bin/cargo"), `#!/bin/bash\necho "cargo $*"\nexit ${code}\n`, { mode: 0o755 })
    const output = path.join(base, "output")
    fs.writeFileSync(output, "")
    const run = childProcess.spawnSync("bash", ["--noprofile", "--norc", "-eo", "pipefail", "-c", step], {
      encoding: "utf8",
      env: { ...process.env, PATH: `${base}/bin:${process.env.PATH}`, ARGS: '["test","@root@/a"]', GITHUB_WORKSPACE: "/w", GITHUB_OUTPUT: output },
    })
    expect(workflow).toMatch(/jobs:\n  cargo:\n    runs-on: .+\n    outputs:\n      cargo_exit_code: \$\{\{ steps\.cargo\.outputs\.exit_code \}\}/)
    expect(workflow).toMatch(/  cargo-failed:\n    name: cargo failed\n    needs: cargo\n    if: needs\.cargo\.outputs\.cargo_exit_code != '0'\n    continue-on-error: true/)
    expect(workflow).toContain('echo "::error::cargo exited with status $CARGO_EXIT_CODE"')
    expect(workflow).toContain('exit "$CARGO_EXIT_CODE"')
    expect(run.stdout).toBe(`@@cargo-begin /w\ncargo test /w/a\n\n@@cargo-end ${code}\n`)
    expect(fs.readFileSync(output, "utf8")).toBe(`exit_code=${code}\n`)
    expect(run.status).toBe(0)
    if (code !== 0) {
      const reportStart = workflow.indexOf("        run: |\n", workflow.indexOf("  cargo-failed:"))
      const report = childProcess.spawnSync("bash", ["--noprofile", "--norc", "-eo", "pipefail", "-c", workflow.slice(reportStart + "        run: |\n".length)], {
        encoding: "utf8",
        env: { ...process.env, CARGO_EXIT_CODE: String(code) },
      })
      expect(report.stdout).toBe(`::error::cargo exited with status ${code}\n`)
      expect(report.status).toBe(code)
    }
  })
})
