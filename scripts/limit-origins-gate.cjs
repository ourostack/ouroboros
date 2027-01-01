#!/usr/bin/env node

// A limit needs an origin or it doesn't gate: every number that can stop work says who chose it,
// when, why and how sure they were, so the next reader can tell whether to delete it. Limits from
// before this rule are listed in docs/unowned-limits.json, which may only shrink.

const { execFileSync } = require("child_process")
const fs = require("fs")
const path = require("path")

const CONST = /\b(?:const|static)\s+(?:mut\s+)?([A-Z][A-Z0-9_]*_(?:MAX|LIMIT|CAP|BUDGET)|MAX_[A-Z0-9_]+)\s*[:=]/
const FALLBACK = /\.unwrap_or(?:_default\(\)|(?:_else)?\((?:\|\|\s*)?([^)]*)\)?)/
const LIMIT_WORD = /max(?![a-z])|limit|(?:^|[^a-z])cap(?![a-z])|budget|timeout|deadline|steps|tokens|attempts|retries/i
// `15 min: Ari 12-22, above the longest shell call; guess, not measured`
const ORIGIN = /\S: \w[^,;:]* (?:\d{4}-)?\d{2}-\d{2}, [^;]+; .*\b(?:guess|measured|documented|derived)\b/i
const FAILURE = "who chose this? If nobody, delete it."
const EXAMPLE = "// 15 min: Ari 12-22, above the longest shell call; guess, not measured"
const LIST = "docs/unowned-limits.json"

/** Whether `text` stops something: not zero or one, nor a type's own ceiling (`u64::MAX`), which stops nothing. */
function isLimitValue(text) {
  if (/\b(?:[iu](?:\d+|size)|Duration)::MAX\b/.test(text)) return false
  const name = text.split("::").pop()
  if (/^[A-Z][A-Z0-9_]{2,}$/.test(name)) return name.startsWith("DEFAULT_") || LIMIT_WORD.test(name)
  return /[2-9]|1[\d_]/.test(text)
}

/** The comment beside line `i` and the block right above it, attributes skipped, as one line. */
function commentAt(lines, i) {
  const words = []
  const beside = lines[i].match(/\/\/\s*(.*)$/)
  if (beside) words.push(beside[1])
  for (let j = i - 1; j >= 0; j -= 1) {
    const line = lines[j].trim()
    if (/^#\[.*\]$/.test(line)) continue
    const comment = line.match(/^(?:\/\/[/!]?|\/\*\*?|\*\/?)\s*(.*?)(?:\*\/)?$/)
    if (!comment) break
    words.unshift(comment[1])
  }
  return words.join(" ")
}

/** The lines of the statement that ends at line `i`, as one. */
function statementAt(lines, i) {
  let start = i
  while (start > 0 && i - start < 6 && !/[;{},]\s*$/.test(lines[start - 1])) start -= 1
  return lines.slice(start, i + 1).join(" ").replace(/\/\/.*$/, "")
}

/** Each limit `source` sets: its name, line and whether its origin is written beside it. */
function findLimits(file, source) {
  const lines = source.split(/\r?\n/)
  const tests = lines.findIndex((line, i) => /^#\[cfg\(test\)\]/.test(line) && /^(?:#\[.*\]\s*)*(?:pub )?mod \w+ \{/.test(lines.slice(i + 1, i + 4).join("")))
  const limits = []
  let defaults = null
  lines.slice(0, tests < 0 ? lines.length : tests).forEach((line, i) => {
    if (/^\s*(?:\/\/|\*|\/\*)/.test(line)) return
    const add = (name, value) => limits.push({ file, name, line: i + 1, value, origin: ORIGIN.test(commentAt(lines, i)) })
    const constant = line.match(CONST)
    if (constant) add(constant[1])
    if (!file.endsWith(".rs")) return
    const opened = line.match(/^impl Default for (\w+)/)
    if (opened) defaults = opened[1]
    if (line === "}") defaults = null
    const field = defaults && line.match(/^\s+(\w+): (.+?),?(?:\s*\/\/.*)?$/)
    if (field && LIMIT_WORD.test(field[1]) && isLimitValue(field[2])) add(`${defaults}.${field[1]}`, field[2])
    const preset = line.match(/^(?:pub(?:\([a-z]+\))? )?(?:const )?fn (default_\w+)\(\)/)
    if (preset && LIMIT_WORD.test(preset[1]) && isLimitValue(lines[i + 1] || "")) add(preset[1], lines[i + 1].trim())
    const fallback = line.match(FALLBACK)
    if (!fallback) return
    const value = fallback[1] === undefined ? "default" : fallback[1].trim()
    const statement = statementAt(lines, i)
    if (LIMIT_WORD.test(statement.replace(/\.unwrap_or.*$/, "")) || LIMIT_WORD.test(value)) {
      if (value === "default" ? LIMIT_WORD.test((statement.match(/(\w+)\s*[:=][^:=]/) || [])[1] || "") : isLimitValue(value)) {
        add(`fallback ${value}`, value)
      }
    }
  })
  return limits
}

/** The limits whose origin is written neither beside them nor where the constant they use is defined. */
function unowned(limits) {
  const owned = new Set(limits.filter((limit) => limit.origin && !limit.value).map((limit) => limit.name))
  return limits.filter((limit) => !limit.origin && !owned.has((limit.value || "").split("::").pop()))
}

function count(limits) {
  const files = {}
  for (const { file, name } of limits) {
    files[file] = files[file] || {}
    files[file][name] = (files[file][name] || 0) + 1
  }
  return files
}

/** Compares what the code holds with the list of limits from before the rule. */
function checkLimits(limits, listed) {
  const errors = []
  const found = unowned(limits)
  const now = count(found)
  for (const { file, name, line } of found) {
    if (now[file][name] > ((listed[file] || {})[name] || 0)) errors.push(`${file}:${line}: ${name}: ${FAILURE}`)
  }
  for (const [file, names] of Object.entries(listed)) {
    for (const [name, times] of Object.entries(names)) {
      if (((now[file] || {})[name] || 0) < times) errors.push(`${file}: ${name} is settled; take it off ${LIST} (--write does it)`)
    }
  }
  return { errors, left: found.length }
}

function readLimits(root) {
  const files = execFileSync("git", ["ls-files", "engine/*.rs", "src/*.ts", "scripts/*.cjs", "scripts/*.mjs", "deploy/*.mjs", "deploy/*.ts"], { cwd: root, encoding: "utf8" })
  return files.split("\n")
    .filter((file) => file && !/(^|\/)(tests|__tests__)\//.test(file) && fs.existsSync(path.join(root, file)))
    .flatMap((file) => findLimits(file, fs.readFileSync(path.join(root, file), "utf8")))
}

/** Shortens the list to what is still unowned. It never adds to it. */
function shrink(limits, listed) {
  const now = count(unowned(limits))
  const kept = {}
  for (const [file, names] of Object.entries(listed)) {
    for (const [name, times] of Object.entries(names)) {
      const left = Math.min(times, (now[file] || {})[name] || 0)
      if (left > 0) kept[file] = { ...kept[file], [name]: left }
    }
  }
  return kept
}

function runCli(argv = process.argv.slice(2), root = path.resolve(__dirname, "..")) {
  const limits = readLimits(root)
  const listPath = path.join(root, LIST)
  let listed = JSON.parse(fs.readFileSync(listPath, "utf8"))
  if (argv.includes("--write")) {
    listed = shrink(limits, listed)
    fs.writeFileSync(listPath, `${JSON.stringify(listed, null, 2)}\n`)
  }
  const { errors, left } = checkLimits(limits, listed)
  if (errors.length === 0) {
    console.log(`limit origins: pass (${left} from before the rule still have no owner)`)
    return 0
  }
  for (const error of errors) console.error(error)
  console.error(`limit origins: fail (${errors.length}). To keep a limit, say beside it who chose it, when, why and how sure:\n  ${EXAMPLE}`)
  return 1
}

if (require.main === module) process.exitCode = runCli()

module.exports = { checkLimits, count, findLimits, runCli, shrink, unowned }
