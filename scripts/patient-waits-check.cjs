#!/usr/bin/env node

// A test that gives up on a wait early fails when the machine is busy, with nothing wrong in the code.
// This names every wait in a test with a limit shorter than the shared one. It only warns: it never
// holds up a merge.

const fs = require("fs")
const path = require("path")
const ts = require("typescript")

const TESTS = "src/__tests__"
const SHARED = `${TESTS}/test-helpers/patient-waits.ts`
const MARK = /\/\/.*\bmeant to run out\b/

/** The `const` called `name` that `from` sees, or undefined. */
function constant(name, from) {
  for (let at = from.parent; at; at = at.parent) {
    for (const statement of at.statements ?? []) {
      if (!ts.isVariableStatement(statement) || !(statement.declarationList.flags & ts.NodeFlags.Const)) continue
      const found = statement.declarationList.declarations.find((one) => ts.isIdentifier(one.name) && one.name.text === name)
      if (found) return found.initializer
    }
  }
  return undefined
}

/** The shortest limit `node` can give, in milliseconds, or Infinity when it gives none that can be read here. */
function shortest(node) {
  if (!node) return Infinity
  if (ts.isNumericLiteral(node)) return Number(node.text)
  if (ts.isBinaryExpression(node) && node.operatorToken.kind === ts.SyntaxKind.AsteriskToken) return shortest(node.left) * shortest(node.right)
  if (ts.isConditionalExpression(node)) return Math.min(shortest(node.whenTrue), shortest(node.whenFalse))
  if (ts.isObjectLiteralExpression(node)) {
    const timeout = node.properties.find((one) => one.name?.getText() === "timeout")
    return timeout && ts.isShorthandPropertyAssignment(timeout) ? shortest(timeout.name) : shortest(timeout?.initializer)
  }
  return ts.isIdentifier(node) ? shortest(constant(node.text, node)) : Infinity
}

/** Each wait in `source` that gives up sooner than `shared` milliseconds and isn't marked as meant to. */
function findShortWaits(source, shared) {
  const file = ts.createSourceFile("test.ts", source, ts.ScriptTarget.Latest, true)
  const lines = source.split(/\r?\n/)
  const found = []
  const visit = (node) => {
    if (ts.isCallExpression(node) && /^vi\.wait(?:For|Until)$/.test(node.expression.getText())) {
      const ms = shortest(node.arguments[1])
      if (ms < shared) {
        const line = file.getLineAndCharacterOfPosition(node.arguments[1].getStart()).line
        if (!MARK.test(lines[line])) found.push({ line: line + 1, ms })
      }
    }
    ts.forEachChild(node, visit)
  }
  visit(file)
  return found
}

function runCli(root = path.resolve(__dirname, ".."), env = process.env) {
  const helper = ts.createSourceFile(SHARED, fs.readFileSync(path.join(root, SHARED), "utf8"), ts.ScriptTarget.Latest, true)
  const shared = shortest(constant("PATIENCE_MS", helper.endOfFileToken))
  if (shared === Infinity) {
    console.log(`patient waits: not checked, because PATIENCE_MS can't be read from ${SHARED}`)
    return
  }
  let count = 0
  for (const name of fs.readdirSync(path.join(root, TESTS), { recursive: true }).sort()) {
    if (!name.endsWith(".ts")) continue
    const file = `${TESTS}/${name.replaceAll("\\", "/")}`
    const source = fs.readFileSync(path.join(root, file), "utf8")
    if (!/\bvi\.wait(?:For|Until)\b/.test(source)) continue
    for (const { line, ms } of findShortWaits(source, shared)) {
      count += 1
      const says = `This wait gives up after ${ms} ms, which a busy machine can outlast. Leave the limit off: the shared one is ${shared / 1000} seconds and costs a passing test nothing. If it's meant to run out, say so on this line: // meant to run out`
      console.log(env.GITHUB_ACTIONS === "true" ? `::warning file=${file},line=${line}::${says}` : `${file}:${line}: ${says}`)
    }
  }
  console.log(count === 0 ? "patient waits: none too short" : `patient waits: ${count} too short (a warning, nothing fails)`)
}

if (require.main === module) runCli()

module.exports = { findShortWaits, runCli }
