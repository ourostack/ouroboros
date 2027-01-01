// Asks Microsoft Defender about the releases agents are running, and opens an issue when it flags one (#5831).
//
// Defender removed a running ouro-v2 about 16 hours after that build was installed, so one look before a release would
// have missed it. defender-releases.yml looks again every few hours. It only reports: nothing here adds an exclusion,
// restores a file or changes a program to get past a scanner.
//
//   node defender-releases.cjs <owner/repo> <MpCmdRun.exe> <definitions version> <run link> --tell       looks and tells
//   node defender-releases.cjs <owner/repo> <MpCmdRun.exe> <definitions version> <run link> --rehearse   plants a test file, tells nobody

const { spawnSync } = require("node:child_process")
const fs = require("node:fs")
const os = require("node:os")
const path = require("node:path")

const TITLE = "Microsoft Defender flags a published ouro-v2 release"
// Hours back at which to take the release that was newest then. The one that was removed was about 16 hours old.
const AGES = [0, 12, 24, 48]
const CONTROL = "control.txt"
// The standard harmless test file every scanner reports, in pieces so that none of them reports this script.
const controlText = () => ["X5O!P%@AP[4\\PZX54(P^)7CC)7}$", "EICAR-STANDARD-", "ANTIVIRUS-TEST-FILE!$H+H*"].join("")

/** The v2 releases that were newest at each of AGES. */
function releasesInUse(releases, now) {
  const v2 = releases
    .filter((release) => /^v2-\d/.test(release.tagName) && !release.isDraft)
    .sort((a, b) => Date.parse(b.publishedAt) - Date.parse(a.publishedAt))
  const tags = AGES.map((hours) => v2.find((release) => Date.parse(release.publishedAt) <= now - hours * 3600_000)?.tagName)
  if (!tags[0]) throw new Error("GitHub listed no published v2 release, so nothing was checked.")
  return [...new Set(tags.filter(Boolean))]
}

/**
 * What a scan of `root` flagged, as `{ file, threat }`, without the control file. Throws when the scan can't be trusted:
 * the control file has to be found by the same scan, or "nothing found" means nothing.
 */
function readScan({ status, output }, root) {
  if (status !== 0 && status !== 2) throw new Error(`Defender's scan didn't finish (exit ${status}), so nothing is known:\n${output}`)
  const found = []
  let threat = null
  for (const line of output.split(/\r?\n/)) {
    const name = line.match(/^Threat\s+:\s+(.+?)\s*$/)
    if (name) threat = name[1]
    const at = line.indexOf(`${root}\\`)
    if (threat && at > 0 && /^\s+\w+\s+:\s/.test(line)) found.push({ file: line.slice(at + root.length + 1).trim(), threat })
  }
  if (!found.some(({ file }) => file === CONTROL)) {
    throw new Error(`Defender didn't report the test file it must report, so nothing is known about the releases:\n${output}`)
  }
  const said = output.match(/found (\d+) threats?/)
  const threats = (output.match(/^Threat\s+:/gm) ?? []).length
  if (!said || Number(said[1]) !== threats) throw new Error(`Defender's list of threats wasn't read in full:\n${output}`)
  return found.filter(({ file }) => file !== CONTROL)
}

const line = ({ file, threat }) => `${file.replaceAll("\\", "/")}: ${threat}`
const marker = (lines) => `<!-- defender-found: ${JSON.stringify(lines)} -->`

/** Each list the job gave in `issue`, oldest first, from its own words only. */
function allSaid(issue) {
  const own = issue.comments.filter((comment) => comment.author?.login === "github-actions").map((comment) => comment.body)
  return [issue.body, ...own].flatMap((text) => {
    const said = text.match(/<!-- defender-found: (\[.*\]) -->/)
    return said ? [JSON.parse(said[1])] : []
  })
}

/** The issue this job has open, if any. Anybody can open one with the same title, so only its own counts. */
function openIssue(repo, gh) {
  const [issue] = JSON.parse(gh("issue", "list", "-R", repo, "--state", "open", "--author", "app/github-actions",
    "--search", `"${TITLE}" in:title`, "--json", "number,title")).filter(({ title }) => title === TITLE)
  return issue && { number: issue.number, ...JSON.parse(gh("issue", "view", String(issue.number), "-R", repo, "--json", "body,comments")) }
}

/** Opens the issue, or adds to it when what Defender flags has changed. Returns what it did. */
function tell({ repo, issue, found, tags, definitions, run, gh }) {
  const lines = [...new Set(found.map(line))].sort()
  const looked = `Checked ${tags.join(", ")} with definitions ${definitions}, cloud lookups on: ${run}`
  if (!issue) {
    if (lines.length === 0) return `Nothing flagged. ${looked}`
    const body = [
      "On a computer with Defender, the agent running this release can be stopped and its program removed at any moment, as in #5831.",
      `**What it flags**\n\n${lines.map((text) => `- \`${text}\``).join("\n")}`,
      looked,
      [
        "**What to do**",
        "",
        "1. Find out whether it's right. Compare the file with `SHA256SUMS.txt` and the build provenance of its release, and look at what changed since the last release that isn't flagged. A name ending in `!ml` comes from a machine-learning model, which makes a false alarm likely and doesn't prove one.",
        "2. If it's right, or you can't tell, treat it as a security problem in the release and tell the maintainers.",
        "3. If it's wrong, the maintainers can send Microsoft the file at https://www.microsoft.com/wdsi/filesubmission.",
        "",
        "Don't add an exclusion, restore a removed file or change the program to get past the scanner. What happens on a computer where it was removed is for that computer's owner to decide.",
      ].join("\n"),
      "The releases named here are checked again every few hours while this issue is open, and a change is added below.",
      marker(lines),
    ].join("\n\n")
    gh("issue", "create", "-R", repo, "--title", TITLE, "--label", "bug", "--label", "priority", "--body", body)
    return `Opened an issue: ${lines.join("; ")}`
  }
  if (JSON.stringify(allSaid(issue).at(-1)) === JSON.stringify(lines)) return `#${issue.number} already says this. ${looked}`
  const body = [
    lines.length > 0
      ? `**It now flags**\n\n${lines.map((text) => `- \`${text}\``).join("\n")}`
      : "**It no longer flags any of them.** That doesn't say why it did, or bring back a program it removed.",
    looked,
    marker(lines),
  ].join("\n\n")
  gh("issue", "comment", String(issue.number), "-R", repo, "--body", body)
  return `Added to #${issue.number}: ${lines.join("; ") || "nothing flagged any more"}`
}

function run(command, args) {
  const { status, stdout, stderr, error } = spawnSync(command, args, { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 })
  if (error) throw error
  return { status, output: `${stdout}${stderr}`, stdout }
}

function must(command, ...args) {
  const { status, output, stdout } = run(command, args)
  if (status !== 0) throw new Error(`${command} ${args.slice(0, 3).join(" ")} failed (exit ${status}): ${output}`)
  return stdout
}

function main([repo, scanner, definitions, link, mode, ...rest]) {
  if (!["--tell", "--rehearse"].includes(mode) || rest.length > 0) throw new Error(`Say --tell or --rehearse last, not: ${[mode, ...rest].join(" ")}`)
  const gh = (...args) => must("gh", ...args)
  const rehearse = mode === "--rehearse"
  const issue = rehearse ? undefined : openIssue(repo, gh)
  const releases = JSON.parse(gh("release", "list", "-R", repo, "--limit", "1000", "--json", "tagName,publishedAt,isDraft"))
  const named = issue ? allSaid(issue).flat().map((text) => text.split("/")[0]) : []
  const tags = [...new Set([...releasesInUse(releases, Date.now()), ...named])]

  const root = fs.realpathSync.native(fs.mkdtempSync(path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), "defender-")))
  fs.writeFileSync(path.join(root, CONTROL), controlText())
  for (const tag of tags) {
    const folder = path.join(root, tag)
    fs.mkdirSync(folder)
    gh("release", "download", tag, "-R", repo, "-D", folder, "-p", "ouro-v2-*")
    for (const archive of fs.readdirSync(folder)) {
      must("tar", "-xf", path.join(folder, archive), "-C", folder)
      fs.rmSync(path.join(folder, archive))
    }
    const programs = fs.readdirSync(folder, { recursive: true }).filter((file) => /[\\/]ouro-v2(\.exe)?$/.test(file))
    console.log(`${tag}: ${programs.length} builds of ouro-v2`)
    if (programs.length === 0) throw new Error(`${tag} has no ouro-v2 in it, so it wasn't checked.`)
  }
  const planted = `${tags[0]}\\planted\\ouro-v2`
  if (rehearse) {
    fs.mkdirSync(path.join(root, tags[0], "planted"))
    fs.writeFileSync(path.join(root, tags[0], "planted", "ouro-v2"), controlText())
  }

  const found = readScan(run(scanner, ["-Scan", "-ScanType", "3", "-File", root, "-DisableRemediation"]), root)
  if (rehearse && !found.some(({ file }) => file === planted)) throw new Error("The rehearsal's planted file wasn't reported.")
  const say = rehearse ? (...args) => console.log(`Rehearsal, not sent: gh ${args.join(" ")}`) : gh
  console.log(tell({ repo, issue, found, tags, definitions, run: link, gh: say }))
}

module.exports = { allSaid, readScan, releasesInUse, tell }

if (require.main === module) main(process.argv.slice(2))
