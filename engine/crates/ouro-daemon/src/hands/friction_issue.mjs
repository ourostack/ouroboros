// Run from the pinned Desk root. No report file, session, or bundle is passed to Node.
import { readFileSync } from "node:fs"
import { withoutFences } from "./mcp/src/desk/card-text.js"
import { ghRunner } from "./mcp/src/factory/flush.js"
import { isGeneric } from "./mcp/src/factory/kaizen-file.js"
import { fileToolIssue, ownedToolFor, OWNED_TOOLS } from "./mcp/src/factory/tool-issue-file.js"

const gh = ghRunner()
const runner = (args, options) => gh(args[0] === "api" ? [...args, "--hostname", "github.com"] : args, options)
const local = note => ({ result: "not_filed", note: `Nothing filed publicly. ${note}` })
const unknown = { claim: "unknown", claim_note: "Could not verify the claim. Check the issue before taking it." }

function target(url) {
  const parts = /^https:\/\/github\.com\/([^/]+\/[^/]+)\/issues\/([1-9]\d*)$/u.exec(url)
  if (!parts || !Object.values(OWNED_TOOLS).includes(parts[1])) return null
  return { repo: parts[1], number: parts[2], route: `repos/${parts[1]}/issues/${parts[2]}` }
}

async function read(route, pages = false) {
  const args = ["api", route]
  if (pages) args.push("--paginate", "--slurp")
  const response = await runner(args)
  if (response.code !== 0) throw new Error("GitHub read failed")
  const data = JSON.parse(response.stdout)
  if (!pages) return data
  if (!data.length || !data.every(Array.isArray)) throw new Error("Incomplete GitHub listing")
  return data.flat()
}

// gh ouro-pr's claim_lapse_seconds (2026-12-27): a comment does not renew a claim;
// only a later push to an open pull request that references this issue can do that.
const lapse = 7200 * 1000

async function claim({ repo, number, route }) {
  try {
    const issue = await read(route)
    if (issue.state === "closed") return { claim: "closed" }
    if (issue.state !== "open") return unknown
    let owner, since
    for (const comment of await read(`${route}/comments?per_page=100`, true)) {
      const text = withoutFences(comment.body).trimEnd().replace(/\n<!-- ouro-drain-status -->$/u, "").trimEnd()
      const from = /^Taken over by \S+ from ([\w.-]+): /u.exec(text)?.[1]
      const footer = /^<!-- ouro-claim(-release)?: ([\w.-]+) -->$/u.exec(text.split("\n").at(-1))
      if (!footer) continue
      const [, released, name] = footer
      if (released) {
        if (owner === name) owner = undefined
        continue
      }
      const at = Date.parse(comment.created_at)
      if (!Number.isFinite(at)) return unknown
      if (!owner || owner === name || from === owner || at - since > lapse) {
        owner = name
        since = at
      }
    }
    if (!owner) return { claim: "unclaimed" }
    if (Date.now() - since > lapse) {
      const cites = new RegExp(`(close[sd]?|fix(e[sd])?|resolve[sd]?|refs|relates +to) +#${number}(?!\\d)`, "iu")
      for (const pull of await read(`repos/${repo}/pulls?state=open&per_page=100`, true)) {
        if (!cites.test(pull.body) || !pull.head.repo) continue
        const head = pull.head.repo.full_name
        if (!/^[\w.-]+\/[\w.-]+$/u.test(head)) return unknown
        const ref = encodeURIComponent(`refs/heads/${pull.head.ref}`)
        const activity = await read(`repos/${head}/activity?ref=${ref}&per_page=1`)
        if (!Array.isArray(activity)) return unknown
        if (activity.length) since = Math.max(since, Date.parse(activity[0].timestamp))
      }
      if (!Number.isFinite(since)) return unknown
      if (Date.now() - since > lapse) return { claim: "unclaimed" }
    }
    return { claim: "claimed", claimed_by: owner }
  } catch {
    return unknown
  }
}

async function report({ check, product, title, body, previous }) {
  if (check !== undefined) {
    const issue = target(check)
    return issue ? { url: check, ...await claim(issue) } : unknown
  }
  const tool = ownedToolFor(product)
  if (!tool) return local("No owned queue for this component. Keep it on your desk.")
  if (!isGeneric(title) || !isGeneric(body)) return local("Remove private paths, email addresses and credentials from the public text.")
  const repo = OWNED_TOOLS[tool]
  const prior = target(previous)
  if (previous != null && !prior) return local("Check the invalid issue link on this offer before retrying.")
  if (prior) {
    if (prior.repo !== repo) return local("This report already links to a different repository. Check its fingerprint.")
    const issue = await read(prior.route).catch(() => null)
    if (issue?.state === "open") {
      return { result: "known", url: previous, note: "Already linked. No new text sent." }
    }
    if (issue?.state !== "closed") return { result: "unknown", url: previous, ...unknown, note: "Could not check the linked issue. No new text sent." }
  }
  // Desk can follow a closed duplicate to another repository. Keep the public text
  // in the queue selected for this component, before a comment can be posted.
  const sameQueue = (args, options) => {
    const route = args.find(arg => arg.startsWith("repos/"))
    if (route && route !== `repos/${repo}` && !route.startsWith(`repos/${repo}/`)) {
      throw Object.assign(new Error("Different issue queue"), { code: "different_queue" })
    }
    return runner(args, options)
  }
  const filed = await fileToolIssue(process.env, { tool, title, body, runner: sameQueue })
  if (filed.result === "not_filed") {
    if (filed.reason === "different_queue") return local("The previous issue points to a different repository. Check which team owns the problem.")
    if (filed.reason === "no_suitable_account") return local("Check that gh is signed in with access to the tool's repository.")
    if (["invalid_title", "invalid_body", "not_generic"].includes(filed.reason)) return local(`Revise the public text (${filed.reason}).`)
    return { result: "unknown", note: `Desk could not confirm filing (${filed.reason}). Check ${repo} before retrying.` }
  }
  const issue = target(filed.url)
  if (issue?.repo !== repo || !["filed", "known"].includes(filed.result)) throw new Error("Invalid filing receipt")
  return { result: filed.result, url: filed.url }
}

const input = JSON.parse(readFileSync(0, "utf8"))
process.stdout.write(JSON.stringify(await report(input)))
