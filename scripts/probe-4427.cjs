const fs = require("node:fs")
const os = require("node:os")
const path = require("node:path")
const cp = require("node:child_process")
const { createHash } = require("node:crypto")
const assert = require("node:assert/strict")

const fixedVersion = "0.1.0-alpha.3569"
const firstFix = "62c75432c904ff2b999eeb60052f148a3e4f0477"
const evidence = path.resolve("probe-4427-evidence")
fs.mkdirSync(evidence, { recursive: true })
const root = fs.mkdtempSync(path.join(os.tmpdir(), "published-4427-"))
const report = { run: process.env.GITHUB_RUN_ID, revision: process.env.GITHUB_SHA, boundary: [], releases: [] }
const hash = (bytes, algorithm = "sha256", encoding = "hex") => createHash(algorithm).update(bytes).digest(encoding)
const run = (file, args, options = {}) => cp.execFileSync(file, args, { encoding: "utf8", timeout: 180_000, ...options })

async function get(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(60_000) })
  assert.equal(response.status, 200, url)
  return response
}

async function download(manifest) {
  const bytes = Buffer.from(await (await get(manifest.dist.tarball)).arrayBuffer())
  const sri = manifest.dist.integrity
  const [algorithm, expected] = sri.split("-")
  assert.equal(hash(bytes, algorithm, "base64"), expected, "npm tarball integrity")
  const tarball = path.join(root, `${manifest.version}.tgz`)
  fs.writeFileSync(tarball, bytes)
  const updater = run("tar", ["-xOf", tarball, "package/dist/heart/versioning/self-update.js"])
  return { tarball, sha256: hash(bytes), updaterSha256: hash(updater), hasFix: updater.includes("previousFrees") }
}

async function discover() {
  const registry = await (await get("https://registry.npmjs.org/@ouro.bot%2fcli")).json()
  const versions = Object.keys(registry.versions)
    .filter(v => /^0\.1\.0-alpha\.\d+$/.test(v) && +v.split(".").at(-1) >= 3530 && +v.split(".").at(-1) <= 3569)
    .sort((a, b) => +a.split(".").at(-1) - +b.split(".").at(-1))
  let before
  let after
  for (const version of versions) {
    const manifest = registry.versions[version]
    const artifact = await download(manifest)
    let containsFix = null
    if (manifest.gitHead) {
      const ancestry = cp.spawnSync("git", ["merge-base", "--is-ancestor", firstFix, manifest.gitHead])
      assert.ok([0, 1].includes(ancestry.status), `source ancestry available for ${version}`)
      containsFix = ancestry.status === 0
      assert.equal(artifact.hasFix, containsFix, "source ancestry agrees with published JS")
    }
    report.boundary.push({ version, published: registry.time[version], gitHead: manifest.gitHead, containsFix, ...artifact, tarball: undefined })
    if (!artifact.hasFix) before = { manifest, artifact }
    if (version === fixedVersion) after = { manifest, artifact }
  }
  assert.ok(before && after, "a published before and after exist")
  assert.ok(after.artifact.hasFix)
  report.lastPreFix = before.manifest.version
  fs.writeFileSync(path.join(evidence, "boundary.json"), JSON.stringify(report.boundary, null, 2))
  return [before, after]
}

async function evaluate(selected) {
  const { manifest, artifact } = selected
  const prefix = path.join(root, `runner-${manifest.version}`)
  const home = path.join(root, `home-${manifest.version}`)
  fs.mkdirSync(home)
  const env = {
    PATH: process.env.PATH, HOME: home, USERPROFILE: home, TMPDIR: root,
    npm_config_cache: path.join(root, "npm-cache"), npm_config_userconfig: path.join(home, ".npmrc"),
    OURO_SELF_UPDATE_E2E: "1",
  }
  run("npm", ["install", "--prefix", prefix, "--ignore-scripts", "--no-audit", "--no-fund", artifact.tarball], { env, timeout: 480_000 })
  const packageRoot = path.join(prefix, "node_modules", "@ouro.bot", "cli")
  const actual = JSON.parse(fs.readFileSync(path.join(packageRoot, "package.json")))
  assert.equal(actual.version, manifest.version)
  assert.equal(hash(fs.readFileSync(path.join(packageRoot, "dist", "heart", "versioning", "self-update.js"))), artifact.updaterSha256)
  const versionOutput = run(process.execPath, [path.join(packageRoot, "dist", "heart", "daemon", "ouro-entry.js"), "--version"], { env }).trim()
  assert.equal(versionOutput, manifest.version)
  const resultFile = path.join(evidence, `${manifest.version}.json`)
  const output = run(process.execPath, [__filename, "--worker", packageRoot, resultFile], { env, timeout: 240_000 })
  console.log(output)
  const result = JSON.parse(fs.readFileSync(resultFile))
  report.releases.push({ version: actual.version, versionOutput, tarballSha256: artifact.sha256, updaterSha256: artifact.updaterSha256, ...result })
}

async function worker(packageRoot, resultFile) {
  const moduleAt = file => require(path.join(packageRoot, "dist", ...file.split("/")))
  const { runSelfUpdate } = moduleAt("heart/versioning/self-update.js")
  const { createDefaultSelfUpdateDeps } = moduleAt("heart/versioning/self-update-defaults.js")
  const { installRelease } = moduleAt("heart/versioning/release-sources.js")
  const vm = moduleAt("heart/versioning/ouro-version-manager.js")
  const intent = moduleAt("heart/versioning/version-intent.js")
  const state = moduleAt("heart/versioning/update-state.js")
  const { rollBack } = moduleAt("heart/daemon/versions-here.js")
  const { installOuroCommand } = moduleAt("heart/versioning/ouro-path-installer.js")
  const version = require(path.join(packageRoot, "package.json")).version
  const fixed = version === fixedVersion || process.argv[5] === "fixed"
  const MiB = 1024 ** 2
  const previous = "0.1.0-alpha.3232"
  const spare = "0.1.0-alpha.3200"
  const target = "0.1.0-alpha.9002"
  const scenarios = [
    { name: "impossible-20MiB", free: 20, payload: 90, mode: "npm-fail", impossible: true },
    { name: "impossible-zero", free: 0, payload: 90, mode: "npm-fail", impossible: true },
    { name: "impossible-hardlinks", free: 20, payload: 90, mode: "npm-fail", shared: true, impossible: true },
    { name: "npm-required-20MiB", free: 20, payload: 30, mode: "npm-fail", impossible: true },
    { name: "npm-failure-after-reclaim-lean", free: 160, payload: 90, mode: "npm-fail", removed: true },
    { name: "npm-failure-after-reclaim-full", free: 50, payload: 90, mode: "npm-fail", lean: false, removed: true },
    { name: "npm-failure-with-room", free: 600, payload: 90, mode: "npm-fail" },
    { name: "fitting-spare-reclaim", free: 150, payload: 90, mode: "share", updated: true },
    { name: "fitting-previous-reclaim-no-npm", free: 20, payload: 30, mode: "share", updated: true },
    { name: "fitting-npm", free: 600, payload: 90, mode: "npm-ok", updated: true },
  ]
  const results = []
  for (const scenario of scenarios) {
    const fixture = fs.mkdtempSync(path.join(os.homedir(), `${scenario.name}-`))
    const cli = path.join(fixture, ".ouro-cli")
    const versionDir = v => path.join(cli, "versions", v)
    const pkg = v => path.join(versionDir(v), "node_modules", "@ouro.bot", "cli")
    const write = (file, data) => { fs.mkdirSync(path.dirname(file), { recursive: true }); fs.writeFileSync(file, data) }
    const skeleton = v => {
      write(path.join(pkg(v), "package.json"), JSON.stringify({ name: "@ouro.bot/cli", version: v, bin: { ouro: "dist/heart/daemon/ouro-entry.js" } }))
      write(path.join(pkg(v), "npm-shrinkwrap.json"), JSON.stringify({ lockfileVersion: 3, packages: { "": { name: "@ouro.bot/cli", version: v, dependencies: {} } } }))
      write(path.join(pkg(v), "dist", "heart", "daemon", "ouro-entry.js"), `process.stdout.write(${JSON.stringify(v)} + "\\n")`)
      fs.mkdirSync(path.join(pkg(v), "node_modules"), { recursive: true })
      fs.mkdirSync(path.join(versionDir(v), "node_modules", ".bin"), { recursive: true })
    }
    const pad = (file, mib) => {
      const fd = fs.openSync(file, "w")
      const block = Buffer.alloc(MiB, 65)
      for (let i = 0; i < mib; i++) fs.writeSync(fd, block)
      fs.closeSync(fd)
    }
    const allocated = (dir, seen = new Set()) => {
      let total = 0
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const file = path.join(dir, entry.name)
        const stat = fs.lstatSync(file)
        if (entry.isDirectory()) total += allocated(file, seen)
        else if (!seen.has(stat.ino)) { seen.add(stat.ino); total += stat.blocks * 512 }
      }
      return total
    }
    for (const v of [version, previous, spare]) {
      skeleton(v)
      const payload = path.join(pkg(v), "payload")
      if (scenario.shared && v === previous) fs.linkSync(path.join(pkg(version), "payload"), payload)
      else pad(payload, scenario.payload)
      pad(path.join(pkg(v), "node_modules", "synthetic-dependency"), 92 - scenario.payload)
    }
    fs.symlinkSync(versionDir(version), path.join(cli, "CurrentVersion"))
    fs.symlinkSync(versionDir(previous), path.join(cli, "previous"))
    write(path.join(cli, "self-update.json"), JSON.stringify({
      schemaVersion: 1, enabled: true, lean: scenario.lean !== false, reserveMb: 64, minMemAvailableMb: 250, keepVersions: 2,
    }))
    const initialBytes = allocated(path.join(cli, "versions"))
    const originalStatfs = fs.statfsSync
    fs.statfsSync = file => {
      assert.equal(path.resolve(file), cli, "only this fixture's free space is simulated")
      return { bsize: 1, bavail: scenario.free * MiB + initialBytes - allocated(path.join(cli, "versions")) }
    }
    const counts = { npm: 0, downloads: 0, daemon: 0, restored: [] }
    const deps = createDefaultSelfUpdateDeps({ homeDir: fixture, socketPath: path.join(fixture, "absent.sock") })
    deps.memory = () => ({ availableBytes: 2 * 1024 ** 3, floorBytes: 250 * MiB })
    deps.isDaemonRunning = async () => false
    deps.runningDaemonVersion = async () => null
    deps.restartDaemon = async () => { counts.daemon++; throw new Error("no daemon allowed") }
    let lookup = { latestVersion: target, answers: [{ source: "npmjs", version: target }] }
    if (scenario.mode === "share") {
      const release = path.join(fixture, "release")
      const source = path.join(release, "package")
      fs.mkdirSync(source, { recursive: true })
      skeleton(target)
      fs.cpSync(pkg(target), source, { recursive: true })
      fs.rmSync(versionDir(target), { recursive: true })
      const tarball = path.join(fixture, "target.tgz")
      run("tar", ["-czf", tarball, "-C", release, "package"])
      lookup = { latestVersion: target, answers: [{ source: "github", version: target, tarballUrl: "https://synthetic.invalid/target.tgz", sha256: hash(fs.readFileSync(tarball)) }] }
    }
    deps.lookupLatest = async () => lookup
    deps.install = (v, found, beforeNpm, beforeUnpack) => installRelease(v, found, cli, {
      beforeNpm, beforeUnpack,
      githubOnly: scenario.mode === "share",
      fetchJson: async () => { throw new Error("synthetic release requires npm") },
      download: async (_url, file) => { counts.downloads++; fs.copyFileSync(path.join(fixture, "target.tgz"), file) },
      execFile: async (file, args) => {
        if (file === "tar") return run(file, args)
        assert.equal(file, "npm")
        counts.npm++
        const staging = args[args.indexOf("--prefix") + 1]
        write(path.join(staging, "partial-install"), "synthetic partial npm write")
        if (scenario.mode !== "npm-ok") throw new Error("npm error code EACCES: injected install failure")
        skeleton(v)
        fs.cpSync(versionDir(v), staging, { recursive: true })
        fs.rmSync(versionDir(v), { recursive: true })
        return ""
      },
    })
    let result
    try { result = await runSelfUpdate(deps) } finally { fs.statfsSync = originalStatfs }
    const snapshot = () => {
      const prev = vm.getPreviousVersion({ homeDir: fixture })
      return { current: vm.getCurrentVersion({ homeDir: fixture }), previous: prev,
        previousExists: prev ? fs.existsSync(versionDir(prev)) : null,
        held: vm.listInstalledVersions({ homeDir: fixture }), state: state.readUpdateState({ homeDir: fixture }) }
    }
    const after = snapshot()
    const checks = {}
    checks.outcome = result.outcome === (scenario.updated ? "updated" : "install-failed")
    checks.noDanglingPrevious = after.previous === null || after.previousExists
    checks.previousPreservedIfImpossible = !scenario.impossible || fs.existsSync(versionDir(previous))
    checks.failedInstallStaysCurrent = scenario.updated || after.current === version
    checks.removedNameRecorded = !scenario.removed || after.state.removedPrevious === previous
    checks.noPartialActivation = scenario.updated || !after.held.includes(target)
    const text = []
    let exitCode = 0
    const rollbackDeps = {
      homeDir: fixture, bundlesRoot: path.join(fixture, "AgentBundles"), socketPath: path.join(fixture, "absent.sock"),
      getCurrentCliVersion: () => vm.getCurrentVersion({ homeDir: fixture }),
      getPreviousCliVersion: () => vm.getPreviousVersion({ homeDir: fixture }),
      listCliVersions: () => vm.listInstalledVersions({ homeDir: fixture }),
      validateCliVersionForActivation: v => vm.validateInstalledVersionForActivation(v, { homeDir: fixture }),
      activateCliVersion: v => vm.activateVersion(v, { homeDir: fixture }),
      readVersionIntent: () => intent.readVersionIntent({ homeDir: fixture }),
      writeVersionIntent: value => intent.writeVersionIntent(value, { homeDir: fixture }),
      installOuroCommand: () => installOuroCommand({ homeDir: fixture, envPath: path.join(cli, "bin") }),
      installCliVersion: async v => { counts.restored.push(v); skeleton(v) },
      captureV2Command: async () => null,
      sendCommand: async () => { throw new Error("no daemon") },
      writeStdout: value => text.push(value),
      setExitCode: value => { exitCode = value },
    }
    await rollBack({ kind: "rollback" }, rollbackDeps)
    const rolledBack = snapshot()
    checks.rollback = rolledBack.current === (scenario.updated ? version : previous) && exitCode === 0
    checks.rollbackPin = intent.readVersionIntent({ homeDir: fixture })?.mode === "pinned"
    checks.rollbackExecutable = run(process.execPath, [path.join(pkg(rolledBack.current), "dist", "heart", "daemon", "ouro-entry.js")]).trim() === rolledBack.current
    checks.daemonUntouched = counts.daemon === 0
    const expectedRegression = !fixed && (scenario.impossible || scenario.removed)
    const required = Object.entries(checks).filter(([key]) => fixed || !expectedRegression || !["noDanglingPrevious", "previousPreservedIfImpossible", "removedNameRecorded", "rollback", "rollbackPin"].includes(key))
    const unexpected = required.filter(([, passed]) => !passed).map(([key]) => key)
    results.push({ scenario, result, after, rolledBack, rollbackOutput: text, counts, checks, unexpected })
    console.log(JSON.stringify({ version, scenario: scenario.name, outcome: result.outcome, summary: result.summary, checks, unexpected }))
    fs.rmSync(fixture, { recursive: true, force: true })
  }
  fs.writeFileSync(resultFile, JSON.stringify({ cases: results }, null, 2))
}

async function main() {
  if (process.argv[2] === "--worker") return worker(process.argv[3], process.argv[4])
  try {
    const releases = await discover()
    for (const release of releases) await evaluate(release)
    const unexpected = report.releases.flatMap(r => r.cases.filter(c => c.unexpected.length).map(c => `${r.version}: ${c.scenario.name}: ${c.unexpected.join(", ")}`))
    report.verdict = unexpected.length ? "UNEXPECTED FAILURE" : "published fix passes; pre-fix regressions reproduced"
    report.unexpected = unexpected
  } catch (error) {
    report.verdict = "PROOF INCOMPLETE"
    report.error = error.stack
    console.error(error)
  } finally {
    fs.writeFileSync(path.join(evidence, "report.json"), JSON.stringify(report, null, 2))
    const summary = [
      "# Published TypeScript updater #4427", report.verdict,
      `Last pre-fix npm release: ${report.lastPreFix ?? "unverified"}`,
      ...report.releases.flatMap(r => [`## ${r.version}`, `Tarball SHA256: ${r.tarballSha256}`, `Loaded updater SHA256: ${r.updaterSha256}`,
        "| Case | Outcome | Failed requirements |", "| --- | --- | --- |",
        ...r.cases.map(c => `| ${c.scenario.name} | ${c.result.outcome} | ${Object.entries(c.checks).filter(([, ok]) => !ok).map(([key]) => key).join(", ") || "none"} |`)]),
      report.error ?? "", ...(report.unexpected ?? []),
      "Boundaries: registry bytes and --version are real. Target releases and dependency contents are synthetic. Only fixture statfs is simulated; files, allocation, hard links, pruning, staging, state, links, smoke tests, activation, launcher installation and rollback are real. npm install outcomes and rollback downloads are injected. No real low-disk condition, daemon, sign-in or shared installation.",
    ].join("\n\n")
    if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, summary)
    console.log(summary)
    fs.rmSync(root, { recursive: true, force: true })
  }
}
main().catch(error => { console.error(error); process.exitCode = 1 })
