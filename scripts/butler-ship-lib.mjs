// Pure logic and the injected-I/O orchestrator behind scripts/butler-ship.mjs.
// Nothing here touches the network or the host directly: every effect goes through `deps`.
import semver from "semver"
import { imageReference } from "../deploy/unraid/sanctuary-butler-upgrade.mjs"

export const REPO = "ourostack/ouroboros"
export const BUTLER_REPO = "ourostack/butler"
/** The repository a release was built in. The image's name already says it: the harness's images are named ouroboros-butler. */
export const releaseRepo = (version) => imageReference(version).includes("/ouroboros-butler:") ? REPO : BUTLER_REPO
export const REMOTE_NODE = "/usr/local/bin/node"
const AUTHORITY = "/mnt/user/appdata/ouro-authority"
// The live release's own copy of the upgrade script. It verifies whatever is live, and a dry run's preflight uses it.
export const INSTALLED_UPGRADE = `${AUTHORITY}/package/deploy/unraid/sanctuary-butler-upgrade.mjs`
/** Where a ship stages a release's scripts: a folder per release, so two ships never run each other's. */
export const stagedScript = (version, name) => `/tmp/ouro-ship-${version}/${name}`
// Every upgrade, rollback and replay gate process on the host. Its stdout is its log, and the log's name carries the release.
const WORK_PIDS = "$(pgrep -f '^[^ ]*node [^ ]*(butler-upgrade[.]mjs (upgrade|recover)|authority-root-lifecycle[.]js upgrade|replay-gate[.]mjs run)')"
// What the host is doing now: the live image and health, the image its template names, whether an
// upgrade is unfinished, and the work running with the log each process writes.
export const HOST_STATE_PROBE = `echo "@@LIVE:$(docker inspect -f '{{.Config.Image}} {{.State.Status}}/{{.State.Health.Status}}' ouro-butler 2>/dev/null)"; echo "@@PINNED:$(sed -n 's|.*<Repository>\\(.*\\)</Repository>.*|\\1|p' /boot/config/plugins/dockerMan/templates-user/my-ouro-butler.xml 2>/dev/null)"; [ -e ${AUTHORITY}/upgrade.json ] && echo @@UNFINISHED; for p in ${WORK_PIDS}; do echo "@@RUNNING:$p:$(readlink /proc/$p/fd/1)"; done; echo @@END`
// Written by sanctuary-sync-cutover.sh once the bundle owns its own git. From then on the Butler's image must have git.
export const CUTOVER_MARKER = "/mnt/user/appdata/ouro-butler/bundle-backup/cutover-done"
// While either of these exists, a cutover apply is running or a rollback did not finish, so no image may change under it.
export const CUTOVER_UNFINISHED = ["/mnt/user/appdata/ouro-butler/bundle-backup/cutover-applying", "/mnt/user/appdata/ouro-butler/bundle-backup/cutover-ROLLBACK-INCOMPLETE"]
export const CUTOVER_PROBE = `for f in ${CUTOVER_UNFINISHED.join(" ")}; do [ -e "$f" ] && echo "@@CUTOVER-UNFINISHED:$f"; done; [ -e ${CUTOVER_MARKER} ] && echo @@CUTOVER:1 || echo @@CUTOVER:0`
// The first release whose image has git, ssh and the sync wrapper. Set at the M1c release bump; a test keeps it
// above the last release known to ship without sync and no newer than package.json.
export const BUNDLE_SYNC_FIRST_RELEASE = "0.1.0-alpha.991"
export const SEMVER = /^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$/
export const CASE_NAME = /^[a-z0-9][a-z0-9-]*$/

// Eval sandboxes (ouro-eval-*) start and stop containers on the host. The upgrade's root lifecycle scans the running
// containers, and the 1435 ship's upgrade and rollback both failed when one stopped mid-scan, leaving the Butler down.
// Current eval runs label everything they create ouro.eval=1 (and are named eval-sandbox-*); older ones were named ouro-eval-*.
export const EVAL_CONTAINERS_PROBE = "docker ps --filter label=ouro.eval=1 --format '{{.Names}}' && docker ps --filter name=^ouro-eval- --format '{{.Names}}'"

/** Refuses to go on while eval containers run on the host; nothing has changed yet when it throws. */
export async function assertNoEvalContainers(host, deps, when) {
  const probe = await deps.ssh(host, EVAL_CONTAINERS_PROBE)
  if (probe.code !== 0) throw new ShipError(`couldn't list eval containers ${when} (${(probe.stderr || "").trim() || `exit ${probe.code}`}); nothing was changed`)
  const running = probe.stdout.split("\n").map((line) => line.trim()).filter(Boolean)
  if (running.length) throw new ShipError(`eval containers are running on ${host} ${when} (${running.join(", ")}); the upgrade's container scan races them, so stop the eval run and ship again. Nothing was changed`)
  deps.log(`  ok   no eval containers running ${when}`)
}

/** Each attempt writes its own log, so one that stops at once can't overwrite the log of the one that goes on. */
export function logPath(version, attempt) {
  return `/var/log/ouro-upgrade-${version}.${attempt}.log`
}

export function baselineLogPath(version, attempt) {
  return `/var/log/ouro-baseline-${version}.${attempt}.log`
}

// The release's own gate, run against the live version before the upgrade, must finish inside the upgrade's own gate cap.
export const BASELINE_RUN_SECONDS = 95 * 60
export const FAILING_ON_LIVE_TOO = "failing-on-live-too"

export function parseShipArgs(argv, env = {}) {
  const usage = "Usage: butler-ship.mjs <version> [--host sanctuary] [--no-gate] [--no-baseline] [--plant <case>] [--dry-run]"
  const out = { version: undefined, host: env.BUTLER_HOST || "sanctuary", noGate: false, noBaseline: false, plant: undefined, dryRun: false }
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === "--host" && argv[i + 1]) out.host = argv[++i]
    else if (arg === "--plant" && argv[i + 1]) out.plant = argv[++i]
    else if (arg === "--no-gate") out.noGate = true
    else if (arg === "--no-baseline") out.noBaseline = true
    else if (arg === "--dry-run") out.dryRun = true
    else if (!arg.startsWith("--") && out.version === undefined) out.version = arg
    else throw new Error(usage)
  }
  if (!SEMVER.test(out.version || "")) throw new Error(`a semver version is required, e.g. 0.1.0-alpha.873\n${usage}`)
  if (!/^[A-Za-z0-9._-]+$/.test(out.host)) throw new Error("--host must be a plain ssh alias")
  if (out.plant !== undefined && !CASE_NAME.test(out.plant)) throw new Error("--plant takes a case id such as books-up")
  if (out.noGate && out.plant) throw new Error("--plant needs the gate; it cannot be combined with --no-gate")
  return out
}

/** Find the merge commit on main whose subject names the release, e.g. "... (0.1.0-alpha.871) (#1053)". */
export function findReleaseCommit(commits, version) {
  const marker = `(${version})`
  const hit = (Array.isArray(commits) ? commits : []).find((c) => String(c?.commit?.message || "").split("\n")[0].includes(marker))
  return hit ? hit.sha : undefined
}

export const FALLBACK_COMMIT_WALK = 30

/**
 * Fallback when no subject names the version (a stale PR title leaves the squash subject naming an older one):
 * walk main newest-first, read package.json's version at each commit, and pick the OLDEST commit of the newest
 * contiguous run that carries the version. `readVersion(sha)` resolves to a version string or undefined.
 */
export async function findReleaseCommitByPackage(commits, version, readVersion, limit = FALLBACK_COMMIT_WALK, unreadable = []) {
  let oldest
  for (const c of (Array.isArray(commits) ? commits : []).slice(0, limit)) {
    if (!c?.sha) continue
    const read = await readVersion(c.sha)
    // An unreadable commit (gh failed, not JSON, no version) is inconclusive: it neither joins nor ends the run.
    if (typeof read !== "string") { unreadable.push(c.sha); continue }
    if (read === version) oldest = c.sha
    else if (oldest) break
  }
  return oldest
}

export const NPM_PACKAGE = "@ouro.bot/cli"
const COMMIT_SHA = /^[0-9a-f]{40}$/

/**
 * Since versions are set when a change lands on main, no commit subject or package.json names a release. npm records
 * the commit each version was published from (gitHead), and the GitHub release job tags it v<version>; ask those first.
 * A release from the Butler's own repository isn't on npm: its tag is the only record.
 */
export async function findReleaseCommitByRegistry(deps, version) {
  const repo = releaseRepo(version)
  if (deps.npm && repo === REPO) {
    const r = await deps.npm(["view", `${NPM_PACKAGE}@${version}`, "gitHead"])
    const sha = r.code === 0 ? r.stdout.trim() : ""
    if (COMMIT_SHA.test(sha)) return { sha, from: "npm's gitHead" }
  }
  const readObject = async (endpoint) => {
    const r = await deps.gh(["api", `repos/${repo}/${endpoint}`])
    if (r.code !== 0) return undefined
    try { return JSON.parse(r.stdout)?.object } catch { return undefined }
  }
  let object = await readObject(`git/ref/tags/v${version}`)
  if (object?.type === "tag") object = await readObject(`git/tags/${object.sha}`)
  if (object?.type === "commit" && COMMIT_SHA.test(String(object.sha))) return { sha: object.sha, from: `tag v${version}` }
  return undefined
}

export const PUSH_RUN_GRACE_MS = 10 * 60_000

export function commitDate(commits, sha) {
  const hit = (Array.isArray(commits) ? commits : []).find((c) => c.sha === sha)
  const parsed = Date.parse(hit?.commit?.committer?.date || "")
  return Number.isNaN(parsed) ? undefined : parsed
}

/** Decide from the check runs of a commit: "success", "failure" or "pending". */
export function coverageState(runs) {
  const list = Array.isArray(runs) ? runs : []
  if (list.some((r) => r.conclusion === "success")) return "success"
  const finished = list.length > 0 && list.every((r) => r.status === "completed")
  return finished ? "failure" : "pending"
}

export function imageFromConfig(text) {
  const m = /^(?:[^\s]*\/)?(?:ouroboros-)?butler:(\S+)$/.exec(String(text).trim())
  return m ? m[1] : undefined
}

export function splitLines(text) {
  return String(text).split("\n").map((l) => l.replace(/\r$/, ""))
}

export function isCaseLine(line) {
  return line.startsWith('{"id":')
}

export function isSummaryLine(line) {
  return line.startsWith('{"summary":')
}

export function parseJsonLine(line) {
  try { return JSON.parse(line) } catch { return { raw: line } }
}

/**
 * Classify a FINISHED upgrade log (call it only after the upgrade process has exited). The upgrade prints
 * "upgrade FAILED" and "rolling back" before the rollback runs, so these lines are only conclusive at exit.
 * `terminal` is undefined when the log has no recognisable ending.
 */
export function classifyLog(text) {
  const lines = splitLines(text)
  const has = (re) => lines.some((l) => re.test(l))
  if (has(/^GATE PASS/)) return { terminal: "kept", gated: true }
  if (has(/^GATE FAIL/)) return { terminal: "rolled_back" }
  if (has(/ROLLBACK FAILED/)) return { terminal: "failed" }
  if (has(/upgrade FAILED:/)) return { terminal: has(/^ {2}ok {3}rollback:/) ? "rolled_back" : "failed" }
  if (has(/^REFUSING/)) return { terminal: "refused" }
  if (has(/^UPGRADE done/)) return { terminal: "kept", gated: false }
  return { terminal: undefined }
}

export function parseCases(text) {
  const lines = splitLines(text)
  const cases = lines.filter(isCaseLine).map(parseJsonLine)
  const summaryLine = lines.find(isSummaryLine)
  return { cases, summary: summaryLine ? parseJsonLine(summaryLine).summary : undefined }
}

export function parseVerify(text) {
  const lines = splitLines(text)
  const checks = lines.filter((l) => /^ {2}(ok|FAIL)\s/.test(l)).map((l) => ({ ok: l.startsWith("  ok"), line: l.trim() }))
  const butler = lines.map((l) => /^ {2}ok {3}butler: (\S+) running\/healthy/.exec(l)).find(Boolean)
  return { checks, running_image: butler ? butler[1] : undefined }
}

export function rolledBackImage(text) {
  const m = /^GATE FAIL[^\n]*ROLLED BACK to (\S+)/m.exec(String(text))
  return m ? m[1] : undefined
}

/**
 * One row per case: its status on the live version, on the candidate, and what that meant for the release. The candidate's gate
 * already applied the rule (a case that failed on live too does not block); this only lays the two runs side by side.
 */
export function compareCases(liveCases, candidateCases) {
  const status = (list) => new Map((Array.isArray(list) ? list : []).filter((c) => typeof c?.id === "string").map((c) => [c.id, String(c.status)]))
  const live = status(liveCases)
  const candidate = status(candidateCases)
  const verdict = (s) => (s === "fail" ? "blocks" : s === FAILING_ON_LIVE_TOO ? "failing on live too" : s ?? "not run")
  const ids = [...candidate.keys(), ...[...live.keys()].filter((id) => !candidate.has(id))]
  return ids.map((id) => ({ id, live: live.get(id) ?? "not run", candidate: candidate.get(id) ?? "not run", verdict: verdict(candidate.get(id)) }))
}

export function formatComparison(rows) {
  const width = Math.max(4, ...rows.map((r) => r.id.length))
  const line = (a, b, c, d) => `  ${a.padEnd(width)}  ${b.padEnd(19)}  ${c.padEnd(19)}  ${d}`
  return [line("case", "live", "candidate", "verdict"), ...rows.map((r) => line(r.id, r.live, r.candidate, r.verdict === "failing on live too" ? "FAILING ON LIVE TOO (does not block)" : r.verdict === "blocks" ? "BLOCKS" : r.verdict))]
}

export function buildResult({ version, terminal, log, logText, verifyText, verifyCode, baseline }) {
  const { cases, summary } = parseCases(logText)
  const verify = parseVerify(verifyText || "")
  const verifyGreen = verifyCode === 0 && verify.checks.length > 0 && verify.checks.every((c) => c.ok)
  const live = baseline?.cases ? { baseline: { log: baseline.log, ...(baseline.summary ? { summary: baseline.summary } : {}), cases: baseline.cases }, comparison: compareCases(baseline.cases, cases) } : { baseline: { skipped: baseline?.skipped ?? "not run" } }
  const result = { version, result: terminal, running_image: verify.running_image || rolledBackImage(logText) || null, cases, ...(summary ? { summary } : {}), ...live, verify: verify.checks, verify_green: verifyGreen, log }
  const exitCode = terminal === "kept" && verifyGreen ? 0 : 1
  return { result, exitCode }
}

export class ShipError extends Error {}

/**
 * Where this release stands on the host: "upgrading" or "baseline" (an earlier ship of it is at work, writing `log`),
 * "unfinished" (some release's upgrade died partway), "live" (healthy), "unpinned" (live, but it died before its template
 * was pinned) or "absent". Throws when other work is running.
 */
export async function releaseState(version, host, deps) {
  const probe = await deps.ssh(host, HOST_STATE_PROBE)
  const said = (key) => new RegExp(`^@@${key}:(.*)$`, "m").exec(probe.stdout)?.[1] ?? ""
  if (probe.code !== 0 || !/^@@END$/m.test(probe.stdout)) throw new ShipError(`couldn't read what ${host} is running (exit ${probe.code}); nothing was changed`)
  const mine = [logPath, baselineLogPath].map((name) => name(version, "").slice(0, -".log".length))
  // A process that ended between the two looks has no log any more.
  const running = [...probe.stdout.matchAll(/^@@RUNNING:(\d+):(.+)$/gm)].map(([, pid, log]) => ({ pid, log, kind: mine.findIndex((prefix) => log.startsWith(prefix)) }))
  const work = running.filter((p) => p.kind >= 0).sort((a, b) => a.kind - b.kind)[0]
  // The upgrade reads its own lifecycle through a pipe, so beside this release's work a pipe is part of it.
  const other = running.find((p) => p.kind < 0 && !(work && p.log.startsWith("pipe:")))
  if (other) throw new ShipError(`${host} is busy with another upgrade, rollback or gate (pid ${other.pid}, writing ${other.log}); nothing was changed. Ship ${version} again when it ends`)
  if (work) return { state: work.kind === 0 ? "upgrading" : "baseline", log: work.log }
  if (/^@@UNFINISHED$/m.test(probe.stdout)) return { state: "unfinished" }
  const [live, health] = said("LIVE").split(" ")
  if (imageFromConfig(live) !== version || health !== "running/healthy") return { state: "absent" }
  return { state: said("PINNED") && imageFromConfig(said("PINNED")) !== version ? "unpinned" : "live" }
}

/**
 * deps: { gh(args), ssh(host, cmd), scp(local, host, remote), writeTemp(name, content) -> path,
 *         sleep(ms), log(line), now() -> ms }
 * Each of gh/ssh/scp resolves to { code, stdout, stderr }.
 */
export async function ship(opts, deps, timing = {}) {
  const { version, host, noGate, noBaseline, plant, dryRun } = opts
  const t = { poll: 30_000, coverage: 45 * 60_000, image: 30 * 60_000, baseline: 100 * 60_000, upgrade: 90 * 60_000, ...timing }
  const say = (m) => deps.log(`\n== ${m}`)
  const must = (r, what) => {
    if (r.code !== 0) throw new ShipError(`${what} failed (exit ${r.code}): ${String(r.stderr || r.stdout).trim().split("\n").slice(-3).join(" | ")}`)
    return r.stdout
  }
  const waitFor = async (what, limit, probe) => {
    const start = deps.now()
    for (;;) {
      const state = await probe()
      if (state === true) return
      if (deps.now() - start >= limit) throw new ShipError(`timed out waiting for ${what}`)
      await deps.sleep(t.poll)
    }
  }

  say(`plan for ${version} on ${host}${dryRun ? " (dry run: read-only steps only)" : ""}`)
  for (const step of ["resolve the release merge commit", "wait for its coverage-gate", `wait for ${imageReference(version)} on the host`, "read what the host runs before each step: a release already live is only verified, one still shipping is followed, and an upgrade that died partway is rolled back", "stage the release's upgrade and gate scripts", "preflight", ...(noGate || noBaseline ? [] : ["run the release's gate against the live version (the baseline)"]), `start the detached ${noGate ? "UNGATED " : ""}upgrade${plant ? ` (plant ${plant})` : ""}`, "follow the log to a terminal line", "verify"]) deps.log(`  - ${step}`)

  say("1. resolve the release commit")
  const repo = releaseRepo(version)
  const commits = JSON.parse(must(await deps.gh(["api", `repos/${repo}/commits?sha=main&per_page=100`]), "listing main commits"))
  const registered = await findReleaseCommitByRegistry(deps, version)
  if (!registered && repo === BUTLER_REPO) throw new ShipError(`${repo} has no v${version} tag. Its release job tags a version once the image is published, so wait for that job and run this again.`)
  let sha = registered?.sha ?? findReleaseCommit(commits, version)
  if (!sha) {
    deps.log(`  no subject names ${version}; reading package.json at the latest main commits`)
    const unreadable = []
    sha = await findReleaseCommitByPackage(commits, version, async (ref) => {
      const r = await deps.gh(["api", "-H", "Accept: application/vnd.github.raw", `repos/${repo}/contents/package.json?ref=${ref}`])
      if (r.code !== 0) return null
      try { return JSON.parse(r.stdout).version } catch { return null }
    }, FALLBACK_COMMIT_WALK, unreadable)
    if (unreadable.length > 0) deps.log(`  WARN package.json could not be read at ${unreadable.join(", ")}${sha ? `; chose ${sha} without them, so check it is the release merge` : ""}`)
  }
  if (!sha) throw new ShipError(`no commit on main names ${version} in its subject (looked at the latest 100), and neither npm's gitHead nor the v${version} tag exists yet. A release that was just published shows up there only after npm lists it and the verify-npm job tags it, so wait for that job and run this again; if the release never merged, merge it first.`)
  let mergedAt = commitDate(commits, sha)
  if (mergedAt === undefined) {
    const r = await deps.gh(["api", `repos/${repo}/commits/${sha}`])
    try { mergedAt = commitDate([JSON.parse(r.stdout)], sha) } catch { mergedAt = undefined }
  }
  deps.log(`  ok   ${version} is ${sha}${registered ? ` (${registered.from})` : ""}`)
  const cutover = await deps.ssh(host, CUTOVER_PROBE)
  const cutoverState = /^@@CUTOVER:([01])$/m.exec(cutover.stdout)
  if (cutover.code !== 0 || !cutoverState) throw new ShipError(`could not check ${CUTOVER_MARKER} on the host (exit ${cutover.code})`)
  const unfinished = [...cutover.stdout.matchAll(/^@@CUTOVER-UNFINISHED:(.+)$/gm)].map((m) => m[1])
  if (unfinished.length > 0) throw new ShipError(`${unfinished.join(" and ")} exists on the host, so a bundle sync cutover is still applying or its rollback did not finish. Let it finish (or run sanctuary-sync-cutover.sh --rollback again) until that file is gone, then ship ${version}.`)
  if (cutoverState[1] === "1") {
    // The version being shipped, not package.json: on main that keeps the last version set by hand.
    if (!semver.gte(version, BUNDLE_SYNC_FIRST_RELEASE)) throw new ShipError(`${version} has no git in its image, and this host's bundle has already moved to bundle sync (${CUTOVER_MARKER}). First run sanctuary-sync-cutover.sh --rollback on the host, then ship ${version}.`)
    deps.log(`  ok   ${version} carries bundle sync, which this host's bundle uses`)
  }

  say("2. wait for coverage-gate")
  await waitFor(`coverage-gate on ${sha}`, t.coverage, async () => {
    const runs = JSON.parse(must(await deps.gh(["run", "list", "--repo", repo, "--workflow", "coverage-gate", "--commit", sha, "--event", "push", "--json", "status,conclusion"]), "listing coverage-gate runs"))
    const state = coverageState(runs)
    if (runs.length === 0 && mergedAt !== undefined && deps.now() - mergedAt >= PUSH_RUN_GRACE_MS) throw new ShipError(`no push-triggered coverage-gate run exists for ${sha} ${Math.round((deps.now() - mergedAt) / 60_000)} minutes after the merge, so publish-container will never publish ${imageReference(version)}; a workflow_dispatch run does not publish. Re-trigger a push-event run (for example a new commit on main) instead of waiting`)
    if (state === "failure") throw new ShipError(`coverage-gate failed on ${sha}`)
    return state === "success"
  })
  deps.log("  ok   coverage-gate succeeded")

  say("3. wait for the image on the host")
  await waitFor(`${imageReference(version)} to resolve on the host`, t.image, async () => (await deps.ssh(host, `docker manifest inspect ${imageReference(version)} >/dev/null 2>&1`)).code === 0)
  deps.log("  ok   image resolves")

  const preflight = async (script) => {
    say("5. preflight")
    const pre = await deps.ssh(host, `${REMOTE_NODE} ${script} preflight ${version}`)
    pre.stdout.split("\n").forEach((l) => deps.log(l))
    if (pre.code !== 0 || /^PREFLIGHT RED/m.test(pre.stdout) || !/^PREFLIGHT GREEN/m.test(pre.stdout)) throw new ShipError("preflight is not green; nothing was changed")
    await assertNoEvalContainers(host, deps, "before the gate")
  }
  const upgradeScript = stagedScript(version, "sanctuary-butler-upgrade.mjs")
  const gateScript = stagedScript(version, "sanctuary-replay-gate.mjs")
  const stage = async () => {
    say("4. stage scripts")
    must(await deps.ssh(host, `mkdir -p ${stagedScript(version, "")}`), "making the release's script folder")
    for (const remote of [upgradeScript, gateScript]) {
      const src = `deploy/unraid/${remote.split("/").pop()}`
      const body = must(await deps.gh(["api", "-H", "Accept: application/vnd.github.raw", `repos/${repo}/contents/${src}?ref=${sha}`]), `fetching ${src} at ${sha}`)
      // Moved into place whole, because another ship of this release may be starting the same script.
      const arriving = `${remote}.${deps.now()}`
      must(await deps.scp(deps.writeTemp(src.split("/").pop(), body), host, arriving), `copying ${src} to the host`)
      must(await deps.ssh(host, `mv -f ${arriving} ${remote}`), `placing ${src} on the host`)
    }
    deps.log(`  ok   staged scripts from ${sha}`)
  }
  /** Starts the staged upgrade script detached, with its own log, and follows it. */
  const detach = async (args, baseline) => {
    await assertNoEvalContainers(host, deps, "before the upgrade")
    const log = logPath(version, deps.now())
    const env = baseline.cases ? `OURO_REPLAY_BASELINE=${baseline.log} ` : ""
    must(await deps.ssh(host, `${env}setsid nohup ${REMOTE_NODE} ${upgradeScript} ${args} > ${log} 2>&1 < /dev/null & echo started`), "starting the upgrade")
    return follow({ version, host, deps, t, log, baseline })
  }
  const upgrade = (baseline) => {
    say("7. start the detached upgrade")
    return detach(`upgrade ${version}${noGate ? " --no-gate" : ""}${plant ? ` --plant ${plant}` : ""}`, baseline)
  }

  if (dryRun) {
    const { state } = await releaseState(version, host, deps)
    deps.log(`  ok   on ${host}, ${version} is ${state}`)
    if (state === "absent") await preflight(INSTALLED_UPGRADE)
    deps.log("\ndry run complete: only read-only steps ran")
    return { dryRun: true, exitCode: 0 }
  }

  // Nothing is reserved on the host. Each turn reads what runs there now and takes one step, so another ship of this
  // release is joined wherever it stands. Two that start together settle on the host: the older process goes on.
  let ready = false
  let refused = false
  let refusedAgain = false
  const noLiveRun = noGate ? { skipped: "--no-gate" } : noBaseline ? { skipped: "--no-baseline" } : undefined
  let baseline = noLiveRun
  for (;;) {
    const found = await releaseState(version, host, deps)
    // Work that refused a step either shows up now, or ended meanwhile and lets the next try through. If neither, stop.
    if (refusedAgain && !["live", "upgrading", "baseline"].includes(found.state)) throw new ShipError(`something this ship can't follow is upgrading or replaying on ${host}, and refused it; nothing was changed. Ship ${version} again when it ends`)
    // A step answers with the ship's result, or with nothing when the host has to be read again.
    let result
    if (plant && ["live", "upgrading"].includes(found.state)) throw new ShipError(`${version} is already ${found.state}, too late to plant a failure; nothing was changed`)
    if (found.state === "live") {
      deps.log(`  ok   ${version} is already live and healthy, so there is nothing to ship`)
      result = await finish({ version, host, deps, log: null, text: "", terminal: "kept", baseline: baseline ?? { skipped: "already live" } })
    } else if (found.state === "upgrading") {
      deps.log(`  an earlier ship of ${version} is upgrading; following it`)
      result = await follow({ version, host, deps, t, log: found.log, baseline: baseline ?? { skipped: "an earlier ship ran it" } })
    } else if (found.state === "baseline") {
      deps.log(`  an earlier ship of ${version} is running the baseline; following it`)
      baseline = await followBaseline(found.log, host, deps, t)
    } else if (!ready) {
      await stage()
      if (found.state === "absent") await preflight(upgradeScript)
      ready = found.state === "absent"
      if (found.state === "unfinished") {
        say("an earlier upgrade stopped partway: roll it back")
        result = await detach("recover", {})
      } else if (found.state === "unpinned") result = await upgrade({ skipped: "already live" })
    } else if (found.state !== "absent") ready = false
    else if (!baseline) {
      // A case can only show the candidate is worse if it passes on the live version, so the release's own gate runs there
      // first and the upgrade's gate judges against its results.
      say("6. baseline: run the release's gate against the live version")
      const log = baselineLogPath(version, deps.now())
      const started = await deps.ssh(host, `setsid nohup timeout -s KILL ${BASELINE_RUN_SECONDS} ${REMOTE_NODE} ${gateScript} run > ${log} 2>&1 < /dev/null & echo started`)
      baseline = started.code === 0 ? await followBaseline(log, host, deps, t) : { skipped: `the live run did not start (exit ${started.code})` }
      if (baseline === REFUSED) deps.log("  another gate started first")
      else if (baseline.skipped) deps.log(`  WARN no live baseline (${baseline.skipped}); every gate failure will block the release`)
      else deps.log(`  ok   live baseline: ${baseline.cases.filter((c) => c.status === "fail").length} of ${baseline.cases.length} cases fail on the live version too`)
    } else result = await upgrade(baseline)
    const wasRefused = refused
    refused = [result, baseline].includes(REFUSED)
    refusedAgain = wasRefused && refused
    if (baseline === REFUSED) baseline = noLiveRun
    if (result && !refused) return result
  }
}

// How a detached run ends when it isn't the ship's answer: it met older work and stopped, or it rolled back a dead upgrade.
const REFUSED = "refused beside older work"
const endsRefused = (text) => /is already running \(pid \d+\)[^\n]*\s*$/.test(text)
const endsRecovered = (text) => /\nRECOVERED[^\n]*\s*$/.test(text)

/** Follows a log until no upgrade or gate process writes to it, passing each new line to `show`; returns its text. */
async function tail({ host, log, deps, poll, limit, show }) {
  const start = deps.now()
  // The host looks for the process before it reads the log, so the last lines of one that just ended are never missed.
  for (let seen = 0, empty = 0; ; await deps.sleep(poll)) {
    const res = await deps.ssh(host, `r=0; for p in ${WORK_PIDS}; do [ "$(readlink /proc/$p/fd/1)" = ${log} ] && r=1; done; cat ${log} 2>/dev/null; echo "@@RUNNING:$r"`)
    const m = /@@RUNNING:([01])\s*$/.exec(res.stdout)
    if (res.code !== 0 || !m) throw new ShipError(`could not read ${log} on the host (exit ${res.code}); its process may still be running`)
    const text = res.stdout.slice(0, m.index)
    const lines = splitLines(text)
    lines.slice(seen).forEach(show)
    seen = lines.length
    // The detached process may not have started yet on the very first polls.
    if (m[1] === "0" && (text.trim() !== "" || (empty += 1) > 3)) return text
    if (deps.now() - start >= limit) throw new ShipError(`timed out following ${log}; its process may still be running, inspect the host`)
  }
}

/** Follows a release's detached upgrade to its end, whichever ship started it, then verifies. Answers REFUSED when it met older work, and nothing once it rolled back a dead upgrade. */
async function follow({ version, host, deps, t, log, baseline }) {
  deps.log(`\n== 8. follow ${log}`)
  const show = (l) => { if (isCaseLine(l) || isSummaryLine(l) || /^(GATE|UPGRADE|REFUSING|PREFLIGHT|BASELINE)|FAILED|FAILING ON LIVE TOO/.test(l)) deps.log(l) }
  // Only a finished process has a final answer: FAILED and "rolling back" lines appear before the rollback runs.
  const text = await tail({ host, log, deps, poll: t.poll, limit: t.upgrade, show })
  if (endsRefused(text)) return REFUSED
  if (endsRecovered(text)) return undefined
  const { terminal } = classifyLog(text)
  if (!terminal) deps.log(`  the upgrade process exited without a terminal line; ship ${version} again to roll it back and retry`)
  return finish({ version, host, deps, log, text, terminal: terminal ?? "failed", baseline })
}

async function finish({ version, host, deps, log, text, terminal, baseline }) {
  const say = (m) => deps.log(`\n== ${m}`)
  say("9. verify")
  const ver = await deps.ssh(host, `${REMOTE_NODE} ${INSTALLED_UPGRADE} verify`)
  ver.stdout.split("\n").forEach((l) => deps.log(l))
  const { result, exitCode } = buildResult({ version, terminal, log, logText: text, verifyText: ver.stdout, verifyCode: ver.code, baseline })
  if (result.comparison) {
    say("live baseline and candidate, side by side")
    formatComparison(result.comparison).forEach((l) => deps.log(l))
  }
  // The result stays the last line, for whatever reads it.
  deps.log(JSON.stringify(result))
  return { result, exitCode }
}

/**
 * Follows a gate run against the live Butler. Returns { log, cases, summary }, or { skipped } when no usable baseline came
 * out of it, in which case the upgrade's gate stays strict, or REFUSED when it met older work.
 */
async function followBaseline(log, host, deps, t) {
  const show = (l) => { if (isCaseLine(l) || isSummaryLine(l)) deps.log(`  live ${l}`) }
  const text = await tail({ host, log, deps, poll: t.poll, limit: t.baseline, show })
  if (endsRefused(text)) return REFUSED
  const { cases, summary } = parseCases(text)
  const usable = cases.filter((c) => typeof c.id === "string")
  if (usable.length === 0) return { skipped: `the live run wrote no case results to ${log}` }
  return { log, cases: usable.map((c) => ({ id: c.id, status: c.status })), ...(summary ? { summary } : {}) }
}
