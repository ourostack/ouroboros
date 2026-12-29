#!/usr/bin/env node

// For a branch made while pull requests still bumped the version: moves the changelog.json entries the branch added
// into a change note under changes/ (keeping any fix it made to an older entry), puts every release file's version
// back to where the branch started, merges main, and rebuilds the branch as one commit on main. The release job on
// main sets the version now (scripts/release-version.cjs), so a branch that still carries a bump conflicts with every
// other merge, and the preflight refuses any commit that changes the version, even one a later commit undoes, because
// a rebase merge would replay it on main. The single commit carries none.
//
//   npm run release:drop-bump                      (on an unpublished branch)
//   npm run release:drop-bump -- --no-merge        (skip merging main; one commit on where the branch started)
//   npm run release:drop-bump -- --base-ref origin/main

const { execFileSync } = require("child_process")
const fs = require("fs")
const path = require("path")

const { CHANGED_FILES, prepareReleaseVersion } = require("./release-bump.cjs")

const PUBLISH_HINT = "Review and retest. If this branch was already pushed, create a new branch here. Recheck the original PR head and base before publishing with `gh ouro-pr`."

function parseArgs(argv) {
  const options = { baseRef: "origin/main", merge: true }
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    if (arg === "--no-merge") {
      options.merge = false
      continue
    }
    if (arg === "--base-ref") {
      const next = argv[index + 1]
      if (!next) throw new Error("--base-ref requires a value")
      options.baseRef = next
      index += 1
      continue
    }
    throw new Error(`unknown argument: ${arg}`)
  }
  return options
}

function slugify(name) {
  return name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "") || "change"
}

// Splits the branch's changelog.json against `baseChangelog`: the lines of the entries it added (versions the base
// lacks), which go into the change note, and the changelog without those entries, which keeps any fix the branch made
// to an older entry.
function splitChangelog(baseChangelog, headChangelog) {
  const baseVersions = new Set((baseChangelog.versions ?? []).map((entry) => entry?.version))
  const added = (headChangelog.versions ?? []).filter((entry) => !baseVersions.has(entry?.version))
  const lines = []
  for (const entry of [...added].reverse()) {
    for (const change of entry?.changes ?? []) {
      if (!lines.includes(change)) lines.push(change)
    }
  }
  const kept = { ...headChangelog, versions: (headChangelog.versions ?? []).filter((entry) => baseVersions.has(entry?.version)) }
  return { lines, kept }
}

// A name neither this branch nor the base has, so merging main never collides with another change's note.
function freeNotePath(root, slug, baseNotes) {
  for (let suffix = 1; ; suffix += 1) {
    const candidate = `changes/${slug}${suffix === 1 ? "" : `-${suffix}`}.md`
    if (!fs.existsSync(path.join(root, candidate)) && !baseNotes.has(candidate)) return candidate
  }
}

// The branch's commits since `base` that change package.json's version, as scripts/release-preflight.cjs finds them.
function versionChangingCommits(git, base) {
  const versionAt = (spec) => {
    try {
      return JSON.parse(git("show", `${spec}:package.json`)).version
    } catch {
      return undefined
    }
  }
  return git("log", "-G", '^  "version": ', "--format=%H", `${base}..HEAD`, "--", "package.json").split("\n").filter(Boolean)
    .filter((sha) => versionAt(sha) !== versionAt(`${sha}^1`))
}

// Rebuilds the branch as one commit on `base`, with the same tree, named after the branch's first commit of its own.
function squashOnto(git, base) {
  const subjects = git("log", "--reverse", "--no-merges", "--format=%s", `${base}..HEAD`).split("\n").filter(Boolean)
  const [subject = "This branch's change", ...rest] = subjects
  git("reset", "-q", "--soft", base)
  git("commit", "-q", "-m", subject, ...(rest.length > 0 ? ["-m", rest.map((line) => `- ${line}`).join("\n")] : []))
}

function dropBump(options, deps) {
  const { root, git, say } = deps
  const branch = git("rev-parse", "--abbrev-ref", "HEAD").trim()
  if (branch === "main" || branch === "HEAD") {
    throw new Error("refusing to run on main or a detached HEAD; start an unpublished branch from the reviewed PR head first")
  }
  if (git("status", "--porcelain").trim()) {
    throw new Error("the working tree has uncommitted changes; commit or stash them first")
  }

  const [remote] = options.baseRef.split("/")
  if (options.baseRef.includes("/") && git("remote").split("\n").includes(remote)) {
    say(`fetching ${remote}`)
    git("fetch", "-q", remote)
  }
  const mergeBase = git("merge-base", options.baseRef, "HEAD").trim()
  const baseVersion = JSON.parse(git("show", `${mergeBase}:package.json`)).version
  const baseChangelogText = git("show", `${mergeBase}:changelog.json`)
  const baseChangelog = JSON.parse(baseChangelogText)
  const headVersion = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8")).version
  const { lines, kept } = splitChangelog(baseChangelog, JSON.parse(fs.readFileSync(path.join(root, "changelog.json"), "utf8")))
  // Byte for byte the base's file when the branch changed nothing else in it, so merging main stays clean.
  const changelogText = JSON.stringify(kept) === JSON.stringify(baseChangelog) ? baseChangelogText : `${JSON.stringify(kept, null, 2)}\n`

  if (headVersion === baseVersion && lines.length === 0) {
    // A run that stopped on a merge conflict, resolved and run again, still has its bump in the branch's history.
    if (versionChangingCommits(git, mergeBase).length === 0) {
      say(`no version bump to drop: this branch keeps ${baseVersion} and adds no changelog.json lines`)
      return 0
    }
    squashOnto(git, mergeBase)
    say(`rebuilt the branch as one commit on ${options.baseRef}, so no commit on it changes the version`)
    say(PUBLISH_HINT)
    return 0
  }

  const baseNotes = new Set(git("-c", "core.quotePath=false", "ls-tree", "-r", "--name-only", options.baseRef, "--", "changes/").split("\n").filter(Boolean))
  const notePath = lines.length > 0 ? freeNotePath(root, slugify(branch), baseNotes) : null
  const writeVersion = prepareReleaseVersion({ root, version: baseVersion })
  writeVersion()
  fs.writeFileSync(path.join(root, "changelog.json"), changelogText)
  if (notePath) {
    fs.mkdirSync(path.join(root, "changes"), { recursive: true })
    fs.writeFileSync(path.join(root, notePath), `${lines.join("\n\n")}\n`)
  }
  git("add", "--", ...CHANGED_FILES, ...(notePath ? [notePath] : []))
  git("commit", "-q", "-m", notePath
    ? `Move this branch's release note into ${notePath} and leave the version to the release job`
    : "Leave the version to the release job")
  say(notePath
    ? `moved ${lines.length} changelog line(s) into ${notePath} and put the release files back to ${baseVersion}`
    : `put the release files back to ${baseVersion}`)

  if (options.merge) {
    say(`merging ${options.baseRef}`)
    try {
      git("merge", "--no-edit", "-q", options.baseRef)
    } catch {
      const conflicts = git("diff", "--name-only", "--diff-filter=U").trim()
      throw new Error(
        `merging ${options.baseRef} left conflicts outside the release files; resolve them, commit, then run ` +
        `\`npm run release:drop-bump\` again to rebuild the branch as one commit:\n${conflicts}`,
      )
    }
  }
  // A rebase merge replays every commit, so the bump and its undoing must not stay in the branch's history.
  const onto = options.merge ? git("merge-base", options.baseRef, "HEAD").trim() : mergeBase
  squashOnto(git, onto)
  say(`rebuilt the branch as one commit on ${options.merge ? options.baseRef : "where it started"}, so no commit on it changes the version`)
  say(PUBLISH_HINT)
  return 0
}

function runDropBumpCli(argv = process.argv.slice(2), deps = {}) {
  const root = deps.root ?? process.cwd()
  const say = deps.say ?? ((line) => console.log(`[release:drop-bump] ${line}`))
  const fail = deps.fail ?? ((line) => console.error(`[release:drop-bump] ${line}`))
  const git = (...args) => execFileSync("git", args, { cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] })
  try {
    return dropBump(parseArgs(argv), { root, git, say })
  } catch (error) {
    fail(error instanceof Error ? error.message : String(error))
    return 1
  }
}

if (require.main === module) {
  process.exitCode = runDropBumpCli()
}

module.exports = {
  parseArgs,
  runDropBumpCli,
  slugify,
  splitChangelog,
}
