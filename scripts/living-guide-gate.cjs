#!/usr/bin/env node

// docs/living-with-it.md says what living with an agent is like. Every line of it names a lived-in scenario that shows
// it, with that scenario's title, so a line can't outlive its scenario or a letter that now names another one. Whether the
// scenario shows all of the line is for its author and reviewer to check.

const fs = require("fs")
const path = require("path")

const GUIDE = "docs/living-with-it.md"
const RUNNER = "engine/tools/lived-in/run_lived_in.py"
const CITED = /\[([A-Z]{1,2})\]\(\.\.\/engine\/tools\/lived-in\/README\.md#scenarios(?: "([^"]*)")?\)/g

/** Each scenario's title by its letters, from the runner's `TITLES`. */
function scenarioTitles(runner) {
  const block = runner.match(/^TITLES = \{\r?\n([\s\S]*?)^\}/m)
  const titles = new Map([...(block?.[1] ?? "").matchAll(/^ {4}"([A-Z]+)": "(.*)",\r?$/gm)].map(([, id, title]) => [id, title]))
  if (titles.size === 0) throw new Error(`Found no scenario titles in ${RUNNER}. If TITLES moved or changed its form, change scenarioTitles in scripts/living-guide-gate.cjs.`)
  return titles
}

/** What's wrong with the guide: claims are all its lines after the first `##`, except headings. */
function guideProblems(guide, titles) {
  const problems = []
  let claims = false
  guide.split("\n").forEach((line, i) => {
    if (line.startsWith("## ")) claims = true
    if (!claims || !line.trim() || line.startsWith("#")) return
    const at = `${GUIDE}:${i + 1}`
    const cited = [...line.matchAll(CITED)]
    if (cited.length === 0) problems.push(`${at}: this claim names no scenario. Name the one that shows it, or take the claim out.`)
    if ([...line.matchAll(/\[[A-Za-z]{1,2}\]/g)].length > cited.length) problems.push(`${at}: a scenario link isn't in the form [AD](../engine/tools/lived-in/README.md#scenarios "title").`)
    for (const [, id, title] of cited) {
      const now = titles.get(id)
      if (now === undefined) problems.push(`${at}: scenario ${id} is gone. Name another that shows this claim, or take the claim out.`)
      else if (title !== now) problems.push(`${at}: scenario ${id} is now "${now}". Check that it still shows this claim, then put that title in the link.`)
    }
  })
  if (!claims) problems.push(`${GUIDE}: has no claims.`)
  return problems
}

/* v8 ignore start -- the command line; scripts/quick-gates.cjs runs it @preserve */
if (require.main === module) {
  const read = (file) => fs.readFileSync(path.join(__dirname, "..", file), "utf8")
  const problems = guideProblems(read(GUIDE), scenarioTitles(read(RUNNER)))
  if (problems.length > 0) {
    console.error(problems.join("\n"))
    process.exit(1)
  }
  console.log("living guide: every claim names a current scenario")
}
/* v8 ignore stop */

module.exports = { guideProblems, scenarioTitles }
