#!/usr/bin/env node

// engine/words/ holds what the harness itself tells an agent. Every line there names a case in cases.json: a made-up
// moment that goes wrong without the line. This checks that the case is there. That the line is what makes it pass is
// for its author and reviewer to show, by running the case with and without it.

const fs = require("fs")
const path = require("path")

const WORDS = "engine/words"
const CASES = `${WORDS}/cases.json`
const ONE = /^\/\* ([a-z0-9-]+) \*\/ "(?:[^"\\]|\\.)+",?$/
// A sentence that ends inside the quotes, with another after it.
const SECOND = /[.?!)] (?=[A-Z`])/
const PLACES = ["direct", "company", "club", "solo"]

/** What's wrong with the cases themselves. An issue case may have no line: it shows what goes right without one. */
function caseProblems(cases, used, exists = () => true) {
  const problems = []
  const seen = new Set()
  for (const { id, issue, where, given, pass, trial } of cases) {
    if (seen.has(id)) problems.push(`${CASES}: ${id} is there twice.`)
    seen.add(id)
    if (!PLACES.includes(where) || !given || !pass) problems.push(`${CASES}: ${id} needs \`where\` (${PLACES.join(", ")}), \`given\` and \`pass\`.`)
    if (!used.has(id) && !issue) problems.push(`${CASES}: no line names ${id}. Take the case out, or name it on the line it is for.`)
    if (trial && !exists(trial)) problems.push(`${CASES}: ${id} names ${trial}, which isn't there.`)
  }
  return problems
}

/** What's wrong in `files`, the .inc files' text by path, and in `cases`. */
function wordProblems(files, cases, exists) {
  const problems = []
  const known = new Set(cases.map(({ id }) => id))
  const used = new Set()
  for (const [file, text] of Object.entries(files)) {
    const lines = text.trim().split(/\r?\n/)
    const many = lines[0] === "concat!(" && lines.at(-1) === ")"
    if (!many && lines.length > 1) problems.push(`${file}: more than one line goes between \`concat!(\` and \`)\`.`)
    lines.forEach((line, i) => {
      if (many && (i === 0 || i === lines.length - 1)) return
      if (SECOND.test(line)) problems.push(`${file}:${i + 1}: give each sentence a line and a case of its own.`)
      const id = line.trim().match(ONE)?.[1]
      if (id === undefined) problems.push(`${file}:${i + 1}: write this line as \`/* case */ "words"\`, with the case in ${CASES} that fails without it.`)
      else if (!known.has(id)) problems.push(`${file}:${i + 1}: ${CASES} has no case ${id}. Add the moment that goes wrong without this line, or take the line out.`)
      else used.add(id)
    })
  }
  if (Object.keys(files).length === 0) problems.push(`${WORDS}: has no words.`)
  return [...problems, ...caseProblems(cases, used, exists)]
}

/* v8 ignore start -- the command line; scripts/quick-gates.cjs runs it @preserve */
if (require.main === module) {
  const root = path.join(__dirname, "..")
  const read = (file) => fs.readFileSync(path.join(root, file), "utf8")
  const names = fs.readdirSync(path.join(root, WORDS), { recursive: true }).map((name) => `${WORDS}/${name.split(path.sep).join("/")}`)
  const files = Object.fromEntries(names.filter((name) => name.endsWith(".inc")).map((name) => [name, read(name)]))
  const problems = wordProblems(files, JSON.parse(read(CASES)), (file) => fs.existsSync(path.join(root, file)))
  if (problems.length > 0) {
    console.error(problems.join("\n"))
    process.exit(1)
  }
  console.log("harness words: every line names a case")
}
/* v8 ignore stop */

module.exports = { wordProblems }
