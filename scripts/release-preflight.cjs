#!/usr/bin/env node

const { execFileSync, execSync } = require("child_process")
const path = require("path")
const fs = require("fs")
const semver = require("semver")
const { isDeepStrictEqual } = require("util")

const { validateChangelog } = require("./changelog-gate.cjs")
const {
  NOTES_README,
  isChangeNotePath,
  pathRequiresChangelogFreshness,
  versionBumpRequired,
  wrapperPackageChanged,
} = require("./release-paths.cjs")
const { parseChangeNote } = require("./release-version.cjs")
const { validatePackageAssets } = require("./package-assets.cjs")
const { validateTrustedPublisherLocalContract } = require("./npm-trusted-publishers.cjs")
const { validateIntentionalDebtFile, validDateOnly } = require("./intentional-debt-gate.cjs")
const { runQuickGates } = require("./quick-gates.cjs")

function splitLines(output) {
  return output
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean)
}

function parseArgs(argv) {
  const options = { baseRef: "origin/main" }
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    if (arg === "--base-ref") {
      const next = argv[index + 1]
      if (!next) {
        throw new Error("--base-ref requires a value")
      }
      options.baseRef = next
      index += 1
      continue
    }
    // For CI, whose `static-checks` job runs the quick gates: a failed preflight there cancels the tests too.
    if (arg === "--static-checked") {
      options.staticChecked = true
      continue
    }
    throw new Error(`unknown argument: ${arg}`)
  }
  return options
}

// npm 11 and older install from npm-shrinkwrap.json. npm 12, GitHub's security alerts and worktree-bootstrap.cjs read
// package-lock.json. The two must be the same, or they describe versions someone else isn't running.
function assessLockfileVersionSync(cliVersion, packageLock, shrinkwrap) {
  const records = [
    ["package-lock.json", packageLock],
    ["npm-shrinkwrap.json", shrinkwrap],
  ]
  const mismatches = records.flatMap(([label, lockfile]) => {
    const versions = [lockfile?.version, lockfile?.packages?.[""]?.version]
    return versions.every((version) => version === cliVersion)
      ? []
      : [`${label} must match @ouro.bot/cli version ${cliVersion}`]
  })
  if (!isDeepStrictEqual(packageLock, shrinkwrap)) mismatches.push("package-lock.json must be a copy of npm-shrinkwrap.json: cp npm-shrinkwrap.json package-lock.json")
  return mismatches.length === 0
    ? { ok: true, message: `lockfile versions aligned (${cliVersion})` }
    : { ok: false, message: mismatches.join("\n") }
}

function classifyOperationalContractChange(file) {
  const persistedSchemaPaths = [
    "src/rsvp/snapshot.ts",
    "src/rsvp/migration.ts",
    "src/rsvp/config.ts",
    "src/rsvp/outbound-state.ts",
    "src/senses/context-packets.ts",
    "src/senses/bluebubbles/outbound-state.ts",
    "src/senses/bluebubbles/semantic-receipts.ts",
    "src/heart/run-ledger.ts",
    "src/heart/autonomy-budget.ts",
  ]
  if (persistedSchemaPaths.includes(file)) {
    return {
      kind: "persisted-schema",
      message: `persisted schema changed: ${file}`,
    }
  }

  if (file.startsWith("src/__fixtures__/") || file.endsWith(".fixture.json") || file.endsWith(".trace.json")) {
    return {
      kind: "replay-fixture",
      message: `replay fixture changed: ${file}`,
    }
  }

  if (
    file === "src/heart/daemon/doctor.ts" ||
    file === "src/rsvp/diagnostics.ts" ||
    file === "src/rsvp/incident-bundle.ts"
  ) {
    return {
      kind: "doctor-category",
      message: `doctor category/check surface changed: ${file}`,
    }
  }

  return null
}

function summarizeOperationalContractChanges(changedFiles) {
  const changes = changedFiles
    .map(classifyOperationalContractChange)
    .filter(Boolean)
  const priority = ["persisted-schema", "replay-fixture", "doctor-category"]
  const kinds = priority.filter((kind) => changes.some((change) => change.kind === kind))
  return { kinds, messages: changes.map((change) => change.message) }
}

function formatOperationalContractMessages(operationalContracts) {
  return operationalContracts.kinds.length > 0
    ? [`operational contracts: ${operationalContracts.kinds.join(", ")}`, ...operationalContracts.messages]
    : []
}

function formatPathList(files) {
  const shown = files.slice(0, 8).join(", ")
  return files.length > 8 ? `${shown}, and ${files.length - 8} more` : shown
}

const DROP_BUMP_HINT =
  "If already published, start a new branch from the reviewed PR head first. Run `npm run release:drop-bump` " +
  "on the unpublished branch: it moves the changelog lines into a change note and rebuilds the branch as one commit on main."

// What the branch started from: its merge base's version, intentional debt, changelog versions and change notes, and the
// notes on the base ref's tip, whose names a new note must not take.
function readBaseState(baseRef, execFileSyncImpl) {
  const git = (...args) => execFileSyncImpl("git", args, { encoding: "utf-8", stdio: ["ignore", "pipe", "ignore"] })
  const mergeBase = git("merge-base", baseRef, "HEAD").trim()
  const show = (file) => {
    try {
      return git("show", `${mergeBase}:${file}`)
    } catch {
      return null
    }
  }
  const packageJson = show("package.json")
  // npm reads the shrinkwrap first where a package has both.
  const lock = show("npm-shrinkwrap.json") ?? show("package-lock.json")
  // A base file that can't be read excuses nothing, and its repair must be able to land.
  let debt
  try {
    debt = JSON.parse(show("docs/intentional-debt.json"))
  } catch {
    debt = undefined
  }
  const changelog = show("changelog.json")
  const versions = changelog ? JSON.parse(changelog).versions : undefined
  const versionOf = (spec) => {
    try {
      return JSON.parse(git("show", spec)).version
    } catch {
      return undefined
    }
  }
  // Every commit a rebase merge would replay that changes package.json's version, even one a later commit undoes.
  const versionCommits = splitLines(
    git("log", "-G", '^  "version": ', "--format=%H%x1f%s", `${baseRef}..HEAD`, "--", "package.json"),
  ).flatMap((line) => {
    const [sha, subject] = line.split("\x1f")
    const to = versionOf(`${sha}:package.json`)
    const from = versionOf(`${sha}^1:package.json`)
    return to !== undefined && to !== from ? [{ sha, subject, from, to }] : []
  })
  return {
    mergeBase,
    lock: lock ? JSON.parse(lock) : undefined,
    debt,
    version: packageJson ? JSON.parse(packageJson).version : undefined,
    changelogVersions: Array.isArray(versions) ? versions.map((entry) => entry?.version) : undefined,
    notes: new Set(splitLines(git("ls-tree", "-r", "--name-only", mergeBase, "--", "changes/"))),
    tipNotes: new Set(splitLines(git("ls-tree", "-r", "--name-only", baseRef, "--", "changes/"))),
    versionCommits,
  }
}

// The release line a version belongs to: everything but the number the release job counts (scripts/release-version.cjs
// counts a prerelease's last number, or else the patch).
function releaseLine(version) {
  const prerelease = semver.prerelease(version)
  return prerelease && typeof prerelease[prerelease.length - 1] === "number"
    ? String(version).replace(/\.\d+$/, "")
    : `${semver.major(version)}.${semver.minor(version)}`
}

// A pull request leaves the version alone: the release job on main gives each landed change the next number. It may
// start a new release line on purpose (0.2.0-alpha.0, or a stable 1.0.0), which the release job then counts from.
function assessReleaseVersionUnchanged(input) {
  if (!input.baseVersion || input.baseVersion === input.headVersion) {
    return { ok: true, message: `release version: left to the release job on main (${input.headVersion})` }
  }
  if (semver.valid(input.baseVersion) && semver.valid(input.headVersion) &&
    semver.gt(input.headVersion, input.baseVersion) && releaseLine(input.headVersion) !== releaseLine(input.baseVersion)) {
    return { ok: true, newLine: true, message: `release version: this branch starts a new release line at ${input.headVersion}` }
  }
  return {
    ok: false,
    message:
      `package.json's version moved from ${input.baseVersion} to ${input.headVersion}, but the release job on main sets ` +
      `the version when a change lands, so a pull request leaves it alone. ${DROP_BUMP_HINT}`,
  }
}

// No commit on the branch may change the version, other than the one that starts the new release line the branch ends
// on. A rebase merge replays every commit, so a bump that a later commit undoes still lands on main as a version change.
function assessCommitVersions(input) {
  const stray = (input.versionCommits ?? []).filter((commit) => !(input.newLineVersion && commit.to === input.newLineVersion &&
    semver.valid(commit.to) && semver.valid(commit.from) && semver.gt(commit.to, commit.from) &&
    releaseLine(commit.to) !== releaseLine(commit.from)))
  if (stray.length === 0) {
    return { ok: true, message: "release version: no commit on this branch changes it" }
  }
  return {
    ok: false,
    message:
      `${stray.map((commit) => `${commit.sha.slice(0, 12)} (${commit.subject}) changes package.json's version from ${commit.from} to ${commit.to}`).join("; ")}. ` +
      "A rebase merge puts every commit on main as it is, so the branch must not carry a version change even when a later " +
      `commit puts the version back. ${DROP_BUMP_HINT}`,
  }
}

// Every pull request that changes something a person would notice adds its own change note: a new Markdown file in
// changes/, one paragraph or bullet per change. The release job folds the notes into changelog.json. A branch that
// starts a new release line (input.newLineVersion) writes that version's changelog.json entry itself instead, because
// the release job publishes the line's first version straight from the commit.
function assessChangeNote(input) {
  const baseVersions = input.baseChangelogVersions
  const addedVersions = baseVersions && Array.isArray(input.changelog?.versions)
    ? input.changelog.versions.map((entry) => entry?.version).filter((version) => !baseVersions.includes(version))
    : []
  const strayVersions = addedVersions.filter((version) => version !== input.newLineVersion)
  if (strayVersions.length > 0) {
    return {
      ok: false,
      message:
        `changelog.json gains an entry for ${strayVersions.join(", ")} on this branch; the release job writes changelog.json ` +
        `from change notes now. ${DROP_BUMP_HINT}`,
    }
  }

  const read = (file) => {
    try {
      return input.readNote(file)
    } catch {
      return null
    }
  }
  // Every release reads changes/README.md to know the history has change notes; without it, no release goes out.
  if (input.changedFiles.includes(NOTES_README) && read(NOTES_README) === null) {
    return {
      ok: false,
      message: `this branch removes ${NOTES_README}, and the release job stops without it, so nothing would release after this lands; restore it`,
    }
  }
  const changedNotes = input.changedFiles.filter(isChangeNotePath)
  const edited = changedNotes.filter((file) => input.existingNotes.has(file) && read(file) !== null)
  if (edited.length > 0) {
    return {
      ok: false,
      message:
        `change note ${formatPathList(edited)} already landed, and its release already used it; put this branch's note ` +
        "in a new file, named after this branch.",
    }
  }
  const tipNotes = input.tipNotes ?? new Set()
  // A note moved to a new name, unchanged, already released under its old one: the release job counts it once too.
  const removedTexts = new Map(changedNotes
    .filter((file) => input.existingNotes.has(file) && read(file) === null)
    .flatMap((file) => {
      try {
        return [[input.readBaseNote?.(file), file]]
      } catch {
        return []
      }
    })
    .filter(([text]) => typeof text === "string"))
  const renamed = []
  const notes = changedNotes
    .filter((file) => !input.existingNotes.has(file))
    .flatMap((file) => {
      const text = read(file)
      if (text !== null && removedTexts.has(text)) {
        renamed.push(`${file} is ${removedTexts.get(text)} renamed, which already released`)
        return []
      }
      return text === null ? [] : [{ file, changes: parseChangeNote(text) }]
    })
  const taken = notes.filter((note) => tipNotes.has(note.file))
  if (taken.length > 0) {
    return {
      ok: false,
      message:
        `${formatPathList(taken.map((note) => note.file))} already exists on ${input.baseRef ?? "origin/main"}: another ` +
        "change took that name. Rename this branch's note to a new file, named after this branch.",
    }
  }
  const empty = notes.filter((note) => note.changes.length === 0)
  if (empty.length > 0) {
    return { ok: false, message: `change note ${formatPathList(empty.map((note) => note.file))} says nothing; write what changed for the people who use it` }
  }

  const needsNote = input.changedFiles.filter(pathRequiresChangelogFreshness)
  // The commit that starts a release line releases its own version, from the entry the branch wrote, and no note.
  if (input.newLineVersion) {
    if (notes.length > 0) {
      return {
        ok: false,
        message:
          `${formatPathList(notes.map((note) => note.file))} would never reach a changelog: this branch starts the release ` +
          `line ${input.newLineVersion}, which releases from changelog.json's entry for ${input.newLineVersion}. Move its ` +
          "lines into that entry and drop the note.",
      }
    }
    if (!addedVersions.includes(input.newLineVersion)) {
      return { ok: false, message: `this branch starts the release line ${input.newLineVersion}; add changelog.json's entry for ${input.newLineVersion}, saying what the line brings` }
    }
  }
  if (notes.length > 0) {
    return { ok: true, message: `change note: ${notes.map((note) => note.file).join(", ")}` }
  }
  if (input.newLineVersion && addedVersions.includes(input.newLineVersion)) {
    return { ok: true, message: `change note: changelog.json's entry for the new release line ${input.newLineVersion}` }
  }
  if (needsNote.length === 0) {
    return { ok: true, message: "change note: not needed (no releasable implementation paths)" }
  }
  return {
    ok: false,
    message:
      (renamed.length > 0 ? `${renamed.join("; ")}; ` : "") +
      `add a change note for ${formatPathList(needsNote)}: a new file changes/<branch-name>.md, named after this ` +
      "branch, saying what changed for the people who use it, one paragraph or bullet per change. The release job adds " +
      "it to changelog.json.",
  }
}

function collectChangedFiles(baseRef, execFileSyncImpl) {
  const git = (...args) => splitLines(execFileSyncImpl("git", args, { encoding: "utf-8" }))
  const committedFiles = git("diff", "--name-only", "--no-renames", `${baseRef}...HEAD`)
  const workingTreeFiles = git("diff", "--name-only", "--no-renames", "HEAD")
  const untrackedFiles = git("ls-files", "--others", "--exclude-standard")

  return Array.from(new Set([...committedFiles, ...workingTreeFiles, ...untrackedFiles])).sort()
}

function assessWrapperPublishSync(input) {
  if (input.localVersion !== input.cliVersion) {
    return {
      ok: false,
      message: `ouro.bot wrapper version ${input.localVersion} must match @ouro.bot/cli version ${input.cliVersion}`,
    }
  }

  return {
    ok: true,
    message: wrapperPackageChanged(input.changedFiles)
      ? "wrapper package changed; the release job publishes it with the next version"
      : "wrapper package unchanged",
  }
}

function readJson(filePath, readFileSyncImpl) {
  return JSON.parse(readFileSyncImpl(filePath, "utf8"))
}

function npmAuditCommand() {
  const auditArgs = "npm audit --audit-level=moderate --json"
  if (process.platform === "win32") return auditArgs
  return `if command -v timeout >/dev/null 2>&1; then timeout 120s ${auditArgs}; else ${auditArgs}; fi`
}

function summarizeNpmAuditPass(output) {
  try {
    const parsed = JSON.parse(String(output))
    const total = parsed?.metadata?.vulnerabilities?.total
    return typeof total === "number" ? `found ${total} vulnerabilities` : "no moderate-or-higher vulnerabilities"
  } catch {
    return splitLines(String(output)).find((line) => /^found \d+ vulnerabilities$/.test(line)) ??
      "no moderate-or-higher vulnerabilities"
  }
}

function summarizeNpmAuditFailure(output) {
  const text = String(output)
  try {
    const parsed = JSON.parse(text)
    const counts = parsed?.metadata?.vulnerabilities
    const vulnerabilities = parsed?.vulnerabilities && typeof parsed.vulnerabilities === "object"
      ? Object.entries(parsed.vulnerabilities)
      : []
    const summary = counts && typeof counts === "object"
      ? `npm audit reported ${counts.moderate ?? 0} moderate, ${counts.high ?? 0} high, ${counts.critical ?? 0} critical vulnerabilities`
      : "npm audit reported moderate-or-higher vulnerabilities"
    const details = vulnerabilities.slice(0, 8).map(([name, value]) => {
      const record = value && typeof value === "object" ? value : {}
      const severity = typeof record.severity === "string" ? record.severity : "unknown"
      const via = Array.isArray(record.via)
        ? record.via
          .map((entry) => entry && typeof entry === "object" && typeof entry.title === "string" ? entry.title : "")
          .filter(Boolean)
          .slice(0, 2)
          .join("; ")
        : ""
      return `${name}: ${severity}${via ? ` (${via})` : ""}`
    })
    return [summary, ...details].join("\n")
  } catch {
    return splitLines(text).slice(-10).join("\n")
  }
}

/**
 * Advisories with no patched release can be accepted only through a reviewed entry in
 * docs/audit-exceptions.json: { items: [{ advisory, package, reason, due }] }. An entry
 * covers exactly one advisory URL/dependency pair and stops covering it on its due date, so an accepted
 * risk is re-decided rather than forgotten: ourostack/.github's npm-advisories job reports it again from main.
 */
function readAuditExceptions(packageRoot) {
  const file = path.join(packageRoot, "docs", "audit-exceptions.json")
  if (!fs.existsSync(file)) return []
  const parsed = JSON.parse(fs.readFileSync(file, "utf-8"))
  const items = Array.isArray(parsed?.items) ? parsed.items : []
  return items.filter((item) => item && typeof item.advisory === "string"
    && typeof item.package === "string" && item.package.trim()
    && typeof item.reason === "string" && item.reason.trim() && validDateOnly(item.due))
}

function auditAdvisories(output) {
  let parsed
  try { parsed = JSON.parse(String(output)) } catch { return [] }
  const vulnerabilities = parsed?.vulnerabilities && typeof parsed.vulnerabilities === "object" ? Object.entries(parsed.vulnerabilities) : []
  const advisories = new Map()
  for (const [packageName, record] of vulnerabilities) {
    for (const entry of Array.isArray(record?.via) ? record.via : []) {
      // npm lists the low ones too once anything reaches the audit level.
      if (!entry || typeof entry !== "object" || entry.severity === "low" || entry.severity === "info") continue
      const url = typeof entry.url === "string" ? entry.url : "(advisory without url)"
      const dependency = typeof entry.name === "string" ? entry.name : packageName
      const key = JSON.stringify([dependency, url])
      // npm lists an advisory once for each range of versions it covers.
      const ranges = [...(advisories.get(key)?.ranges ?? []), entry.range]
      advisories.set(key, { dependency, url, ranges, severity: entry.severity ?? "unknown severity", title: entry.title })
    }
  }
  return [...advisories.values()]
}

function describeAdvisory({ dependency, severity, title, url }) {
  return `${dependency}: ${severity}${title ? ` (${title})` : ""} ${url}`
}

/** Every version of each package a lockfile installs. An alias records its real name, which is what npm audits. */
function lockedVersions(lock) {
  const versions = new Map()
  for (const [location, entry] of Object.entries(lock?.packages ?? {})) {
    if (!location.includes("node_modules/") || typeof entry?.version !== "string") continue
    const name = entry.name ?? location.slice(location.lastIndexOf("node_modules/") + "node_modules/".length)
    versions.set(name, [...(versions.get(name) ?? []), entry.version])
  }
  return versions
}

/**
 * Whether the base already has an advisory, and the change installs no further vulnerable version of its package. One
 * that takes a vulnerable version's place adds nothing, so an update that fixes only some advisories can land.
 */
function advisoryIsOnBase({ dependency, ranges }, baseVersions, headVersions) {
  const vulnerable = (versions) => new Set((versions.get(dependency) ?? []).filter((version) => ranges.some((range) =>
    typeof range === "string" && semver.satisfies(version, range, { includePrerelease: true, loose: true }))))
  const base = vulnerable(baseVersions)
  const head = vulnerable(headVersions)
  const added = [...head].filter((version) => !base.has(version))
  const removed = [...base].filter((version) => !head.has(version))
  return base.size > 0 && head.size > 0 && added.length <= removed.length
}

function runRootDependencyAudit(packageRoot, execSyncImpl, options = {}) {
  try {
    const output = execSyncImpl(npmAuditCommand(), {
      cwd: packageRoot,
      encoding: "utf-8",
      stdio: ["ignore", "pipe", "pipe"],
      timeout: 130_000,
      maxBuffer: 10 * 1024 * 1024,
    })
    const summary = summarizeNpmAuditPass(output)
    return { ok: true, message: `root npm audit: pass (${summary})` }
  } catch (error) {
    const stdout = errorOutputText(error?.stdout)
    const stderr = errorOutputText(error?.stderr)
    const details = summarizeNpmAuditFailure(stdout.trim() ? stdout : stderr)
    const timedOut = error?.signal === "SIGTERM" || error?.status === 124 || error?.status === 137
    // npm has no offline audit to fall back on: `npm audit --offline` checks nothing and reports 0 vulnerabilities.
    if (timedOut || /audit endpoint returned an error|network timeout at:/u.test(`${stdout}\n${stderr}`)) {
      return {
        ok: true,
        message: "root npm audit: unavailable, so the dependencies were not checked " +
          (timedOut ? "(npm's audit service timed out)" : "(npm's audit service failed)"),
      }
    }
    const advisories = auditAdvisories(stdout)
    const exceptions = options.exceptions ?? readAuditExceptions(packageRoot)
    const today = options.today ?? new Date().toISOString().slice(0, 10)
    const active = new Set(exceptions.filter((item) => today < item.due).map((item) => JSON.stringify([item.package, item.advisory])))
    const isAccepted = ({ dependency, url }) => active.has(JSON.stringify([dependency, url]))
    const accepted = advisories.filter(isAccepted)
    const uncovered = advisories.filter((advisory) => !isAccepted(advisory))
    const baseVersions = lockedVersions(options.baseLock)
    const headVersions = lockedVersions(options.headLock)
    const onBase = uncovered.filter((advisory) => advisoryIsOnBase(advisory, baseVersions, headVersions))
    const added = uncovered.filter((advisory) => !onBase.includes(advisory))
    if (advisories.length > 0 && added.length === 0) {
      const reasons = [
        accepted.length > 0 ? `accepted by docs/audit-exceptions.json: ${accepted.map(({ url }) => url).join(", ")}` : "",
        onBase.length > 0 ? "this change adds no advisory" : "",
      ].filter(Boolean)
      return {
        ok: true,
        message: [
          `root npm audit: pass (${reasons.join("; ")})`,
          ...(onBase.length > 0 ? ["already on the base branch, and fixed there by its own pull request:", ...onBase.map(describeAdvisory)] : []),
        ].join("\n"),
      }
    }
    if (onBase.length > 0) {
      return {
        ok: false,
        message: ["root npm audit failed: this change adds vulnerable dependencies", ...added.map(describeAdvisory)].join("\n"),
      }
    }
    return {
      ok: false,
      message: "root npm audit failed: npm audit --audit-level=moderate reported vulnerable dependencies" +
        (details ? `\n${details}` : ""),
    }
  }
}

function errorOutputText(value) {
  return value && typeof value.toString === "function" ? value.toString() : ""
}

function runReleasePreflight(options = {}, deps = {}) {
  const baseRef = options.baseRef ?? "origin/main"
  const execSyncImpl = deps.execSyncImpl ?? execSync
  const execFileSyncImpl = deps.execFileSyncImpl ?? execFileSync
  const readFileSyncImpl = deps.readFileSyncImpl ?? fs.readFileSync
  const packageJsonPath = deps.packageJsonPath ?? path.resolve(__dirname, "../package.json")
  const packageLockPath = deps.packageLockPath ?? path.resolve(__dirname, "../package-lock.json")
  const shrinkwrapPath = deps.shrinkwrapPath ?? path.resolve(__dirname, "../npm-shrinkwrap.json")
  const packageRoot = deps.packageRoot ?? path.resolve(__dirname, "..")
  const wrapperPackageJsonPath =
    deps.wrapperPackageJsonPath ?? path.resolve(__dirname, "../packages/ouro.bot/package.json")
  const changelogPath = deps.changelogPath ?? path.resolve(__dirname, "../changelog.json")
  const intentionalDebtPath = deps.intentionalDebtPath ?? path.resolve(__dirname, "../docs/intentional-debt.json")

  const changedFiles = collectChangedFiles(baseRef, execFileSyncImpl)
  const releasableChanged = versionBumpRequired(changedFiles)
  const packageJson = readJson(packageJsonPath, readFileSyncImpl)
  const packageLock = readJson(packageLockPath, readFileSyncImpl)
  const shrinkwrap = readJson(shrinkwrapPath, readFileSyncImpl)
  const wrapperPackageJson = readJson(wrapperPackageJsonPath, readFileSyncImpl)
  const changelog = readJson(changelogPath, readFileSyncImpl)

  const messages = []
  const errors = []

  const lockfileResult = assessLockfileVersionSync(packageJson.version, packageLock, shrinkwrap)
  if (lockfileResult.ok) {
    messages.push(lockfileResult.message)
  } else {
    errors.push(lockfileResult.message)
  }

  messages.push(releasableChanged
    ? "releasable changes: the release job on main publishes the next version when this lands"
    : "no releasable changes: landing this publishes no new version")

  const baseState = readBaseState(baseRef, execFileSyncImpl)
  const versionResult = assessReleaseVersionUnchanged({ baseVersion: baseState.version, headVersion: packageJson.version })
  if (!versionResult.ok) {
    errors.push(versionResult.message)
  } else {
    messages.push(versionResult.message)
  }
  const commitVersionResult = assessCommitVersions({
    versionCommits: baseState.versionCommits,
    newLineVersion: versionResult.ok && versionResult.newLine ? packageJson.version : undefined,
  })
  if (!commitVersionResult.ok) {
    errors.push(commitVersionResult.message)
  } else {
    messages.push(commitVersionResult.message)
  }

  const changelogResult = validateChangelog(packageJson.version, changelog)
  if (!changelogResult.ok) {
    errors.push(changelogResult.error)
  } else {
    messages.push(`changelog gate: pass (${packageJson.version})`)
  }

  const changeNoteResult = assessChangeNote({
    changedFiles,
    baseRef,
    existingNotes: baseState.notes,
    tipNotes: baseState.tipNotes,
    newLineVersion: versionResult.ok && versionResult.newLine ? packageJson.version : undefined,
    baseChangelogVersions: baseState.changelogVersions,
    changelog,
    readNote: (file) => readFileSyncImpl(path.join(packageRoot, file), "utf8"),
    readBaseNote: (file) => execFileSyncImpl("git", ["show", `${baseState.mergeBase}:${file}`], { encoding: "utf-8", stdio: ["ignore", "pipe", "ignore"] }),
  })
  if (!changeNoteResult.ok) {
    errors.push(changeNoteResult.message)
  } else {
    messages.push(changeNoteResult.message)
  }

  const wrapperResult = assessWrapperPublishSync({
    changedFiles,
    localVersion: wrapperPackageJson.version,
    cliVersion: packageJson.version,
  })
  if (!wrapperResult.ok) {
    errors.push(wrapperResult.message)
  } else {
    messages.push(wrapperResult.message)
  }

  const operationalContracts = summarizeOperationalContractChanges(changedFiles)
  messages.push(...formatOperationalContractMessages(operationalContracts))

  try {
    const intentionalDebtResult = validateIntentionalDebtFile(intentionalDebtPath, deps.now?.() ?? new Date(), baseState.debt)
    if (!intentionalDebtResult.ok) {
      errors.push(intentionalDebtResult.message, ...intentionalDebtResult.errors)
    } else {
      messages.push(intentionalDebtResult.message)
    }
  } catch (error) {
    errors.push(`intentional debt gate: fail (${error instanceof Error ? error.message : String(error)})`)
  }

  const auditResult = runRootDependencyAudit(packageRoot, execSyncImpl, { baseLock: baseState.lock, headLock: shrinkwrap })
  if (!auditResult.ok) {
    errors.push(auditResult.message)
  } else {
    messages.push(auditResult.message)
  }

  const packageAssetResult = validatePackageAssets(packageRoot, undefined, { sourceTree: true })
  if (!packageAssetResult.ok) {
    errors.push(packageAssetResult.message)
  } else {
    messages.push(packageAssetResult.message)
  }

  const trustedPublisherResult = validateTrustedPublisherLocalContract({
    repoRoot: packageRoot,
    readFileSyncImpl,
  })
  if (!trustedPublisherResult.ok) {
    errors.push(...trustedPublisherResult.errors)
  } else {
    messages.push(...trustedPublisherResult.messages)
  }

  if (!options.staticChecked) {
    const quickGates = (deps.runQuickGatesImpl ?? runQuickGates)()
    messages.push(...quickGates.messages)
    errors.push(...quickGates.errors)
  }

  return {
    ok: errors.length === 0,
    baseRef,
    changedFiles,
    releasableChanged,
    messages,
    errors,
  }
}

function runReleasePreflightCli(argv = process.argv.slice(2), deps = {}) {
  const consoleLog = deps.consoleLog ?? console.log
  const consoleError = deps.consoleError ?? console.error
  const exit = deps.exit ?? process.exit
  const runReleasePreflightImpl = deps.runReleasePreflightImpl ?? runReleasePreflight
  let options
  try {
    options = parseArgs(argv)
  } catch (error) {
    consoleError(`release preflight: FAIL`)
    consoleError(error instanceof Error ? error.message : String(error))
    return exit(1)
  }

  const result = runReleasePreflightImpl(options)
  for (const message of result.messages) {
    consoleLog(message)
  }

  if (result.ok) {
    consoleLog("release preflight: pass")
    return 0
  } else {
    consoleError("release preflight: FAIL")
    for (const error of result.errors) {
      consoleError(error)
    }
    return exit(1)
  }
}

function runReleasePreflightCliIfMain(moduleRef = module, requireRef = require, runCli = runReleasePreflightCli) {
  return requireRef.main !== moduleRef ? undefined : runCli()
}

runReleasePreflightCliIfMain()

module.exports = {
  assessChangeNote,
  assessCommitVersions,
  assessLockfileVersionSync,
  assessReleaseVersionUnchanged,
  assessWrapperPublishSync,
  classifyOperationalContractChange,
  collectChangedFiles,
  parseArgs,
  pathRequiresChangelogFreshness,
  readBaseState,
  runReleasePreflightCli,
  runReleasePreflightCliIfMain,
  runReleasePreflight,
  runRootDependencyAudit,
  splitLines,
  versionBumpRequired,
  wrapperPackageChanged,
}
