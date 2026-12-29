#!/usr/bin/env node

const { execFileSync } = require("child_process")
const fs = require("fs")
const path = require("path")
const { isDeepStrictEqual } = require("util")

const ISSUE_TITLE = "Intentional debt is due: "

function validDateOnly(value) {
  if (typeof value !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(value)) return false
  const parsed = new Date(`${value}T00:00:00.000Z`)
  return Number.isFinite(parsed.getTime()) && parsed.toISOString().slice(0, 10) === value
}

/**
 * An open entry fails from its due date on, unless `baseDocument` (the file as the change found it) already has that
 * very entry: a date passing is main's to act on, and would otherwise fail every open pull request at once.
 */
function validateIntentionalDebt(document, now = new Date(), baseDocument = undefined) {
  const errors = []
  const alreadyDue = []
  const baseItems = Array.isArray(baseDocument?.items) ? baseDocument.items : []
  if (!document || typeof document !== "object" || document.schemaVersion !== 1 || !Array.isArray(document.items)) {
    return {
      ok: false,
      errors: ["intentional debt document must have schemaVersion 1 and an items array"],
      message: "intentional debt gate: fail",
    }
  }

  const currentDate = now.toISOString().slice(0, 10)
  const seenIds = new Set()
  let openCount = 0
  document.items.forEach((item, index) => {
    const label = typeof item?.id === "string" && item.id ? item.id : `item ${index + 1}`
    if (!item || typeof item !== "object") {
      errors.push(`${label}: entry must be an object`)
      return
    }
    if (typeof item.id !== "string" || item.id.trim().length === 0) {
      errors.push(`${label}: id is required`)
    } else if (seenIds.has(item.id)) {
      errors.push(`${label}: id must be unique`)
    } else {
      seenIds.add(item.id)
    }
    if (item.status !== "open" && item.status !== "resolved") {
      errors.push(`${label}: status must be open or resolved`)
    }
    if (typeof item.owner !== "string" || item.owner.trim().length === 0) {
      errors.push(`${label}: owner is required`)
    }
    if (!validDateOnly(item.due)) {
      errors.push(`${label}: due must be a real YYYY-MM-DD date`)
    }
    if (typeof item.removalCriteria !== "string" || item.removalCriteria.trim().length === 0) {
      errors.push(`${label}: removalCriteria is required`)
    }
    if (item.status === "open") {
      openCount += 1
      if (validDateOnly(item.due) && currentDate >= item.due) {
        if (baseItems.some((baseItem) => isDeepStrictEqual(baseItem, item))) {
          alreadyDue.push(`${label} (${item.owner}, due ${item.due})`)
        } else {
          errors.push(`${label}: open intentional debt is due ${item.due}; resolve it or give it a later date`)
        }
      }
    }
  })

  return {
    ok: errors.length === 0,
    errors,
    message: errors.length === 0
      ? `intentional debt gate: pass (${openCount} open item${openCount === 1 ? "" : "s"})` +
        (alreadyDue.length > 0 ? `\nalready due on the base branch, and its owner's to act on: ${alreadyDue.join(", ")}` : "")
      : `intentional debt gate: fail (${errors.length} error${errors.length === 1 ? "" : "s"})`,
  }
}

function validateIntentionalDebtFile(filePath, now = new Date(), baseDocument = undefined) {
  return validateIntentionalDebt(JSON.parse(fs.readFileSync(filePath, "utf8")), now, baseDocument)
}

/** Keeps one issue open in `repo` for each entry that is due, and closes it once the entry is resolved or re-dated. */
function tellOwners(document, { repo, now = new Date(), gh }) {
  // With the file as its own base, only an entry that was never valid is an error.
  const { ok, errors } = validateIntentionalDebt(document, now, document)
  if (!ok) throw new Error(`docs/intentional-debt.json is invalid, so nobody was told: ${errors.join("; ")}`)
  const today = now.toISOString().slice(0, 10)
  const due = document.items.filter((item) => item.status === "open" && today >= item.due)
  // Only the issues this job opened: anybody can open one with the same title.
  const open = JSON.parse(gh("issue", "list", "-R", repo, "--state", "open", "--author", "app/github-actions",
    "--search", `"${ISSUE_TITLE.trim()}" in:title`, "--limit", "200", "--json", "number,title"))
    .filter((issue) => issue.title.startsWith(ISSUE_TITLE))
  const said = []
  for (const item of due) {
    const title = `${ISSUE_TITLE}${item.id}`
    if (open.some((issue) => issue.title === title)) {
      said.push(`${item.id}: still due, and its issue is open`)
      continue
    }
    const body = [
      `**For ${item.owner}:** this debt in [\`docs/intentional-debt.json\`](https://github.com/${repo}/blob/main/docs/intentional-debt.json) was due on ${item.due}.`,
      `**What ends it:** ${item.removalCriteria}`,
      "Do that and set the entry's `status` to `resolved`, or give it a later `due` date and say why in the pull request. No other pull request fails because of it, and this issue closes by itself within a day of either change.",
    ].join("\n\n")
    gh("issue", "create", "-R", repo, "--title", title, "--label", "bug", "--assignee", "arimendelow", "--body", body)
    said.push(`${item.id}: due ${item.due}, opened an issue for ${item.owner}`)
  }
  for (const issue of open) {
    if (due.some((item) => issue.title === `${ISSUE_TITLE}${item.id}`)) continue
    gh("issue", "close", String(issue.number), "-R", repo, "--comment", "This entry is no longer due on `main`.")
    said.push(`#${issue.number}: closed, because its entry is no longer due`)
  }
  return said.length > 0 ? said : ["no intentional debt is due"]
}

const DEBT_FILE = path.resolve(__dirname, "../docs/intentional-debt.json")

function runCli(argv = process.argv.slice(2), deps = {}) {
  if (argv[0] === "--tell-owners") {
    const gh = deps.gh ?? ((...args) => execFileSync("gh", args, { encoding: "utf8" }))
    const document = JSON.parse(fs.readFileSync(deps.filePath ?? DEBT_FILE, "utf8"))
    for (const line of tellOwners(document, { repo: argv[1], now: deps.now, gh })) console.log(line)
    return 0
  }
  const result = validateIntentionalDebtFile(path.resolve(argv[0] ?? DEBT_FILE))
  const writer = result.ok ? console.log : console.error
  writer(result.message)
  for (const error of result.errors) console.error(error)
  return result.ok ? 0 : 1
}

if (require.main === module) process.exitCode = runCli()

module.exports = {
  runCli,
  tellOwners,
  validateIntentionalDebt,
  validateIntentionalDebtFile,
  validDateOnly,
}
