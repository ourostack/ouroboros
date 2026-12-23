#!/usr/bin/env node
// The modules a product built on the harness may import, and the names it uses from each: docs/extension-api.json.
// package.json opens exactly these modules (`@ouro.bot/cli/heart/identity`), and nothing else of the harness.
//
// While the Butler's code still lives in this repository, the list is what his code imports from core:
//   node scripts/extension-api.cjs           checks the list and package.json against his code
//   node scripts/extension-api.cjs --write   updates both
//   node scripts/extension-api.cjs --prune-types   after a build: deletes the declarations no open module leads to, since
//                                                  every install of the harness carries what the package ships
const fs = require("node:fs")
const path = require("node:path")
const ts = require("typescript")

const REPO_ROOT = path.resolve(__dirname, "..")
const CONTRACT = "docs/extension-api.json"
/** Modules opened under a name of their own, because their code is a dependency's. */
const ALIASES = { "@ouro.bot/friends": "extension/friends" }

/** The Butler image's own healthcheck and mount audit. Only that image and its host scripts run them; their paths stay until the Butler has his own repo. */
const BUTLER_CONTAINER_FILES = new Set(["heart/daemon/container-healthcheck", "heart/daemon/container-spec-auditor", "heart/daemon/container-spec-auditor-main"])

/** The house's tools and its owner's standing policy: the Butler's, under names from before he had his own product. Only the Butler imports them; they move with him to his own repo. */
const BUTLER_TOOL_FILES = new Set(["heart/steward-policy", "repertoire/house-sweep", "repertoire/tools-house-care", "repertoire/tools-steward-policy", "repertoire/tools-unraid", "repertoire/unraid-client", "repertoire/unraid-restart", "repertoire/unraid-restart-requester"])

/** Whether a module (its path under src/, without .ts) is the Butler's code; every other module is core. */
function isButlerCode(moduleId) {
  return /sanctuary|butler/i.test(moduleId) || moduleId.startsWith("products/") || BUTLER_CONTAINER_FILES.has(moduleId) || BUTLER_TOOL_FILES.has(moduleId)
}

function sourceFiles(dir) {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) return entry.name === "__tests__" ? [] : sourceFiles(full)
    return entry.name.endsWith(".ts") && !entry.name.endsWith(".d.ts") ? [full] : []
  })
}

/** The names a dynamic import takes from its module, or null when they can't be read from the code around it. */
function namesTaken(call) {
  let node = call
  while (ts.isAwaitExpression(node.parent) || ts.isParenthesizedExpression(node.parent)) node = node.parent
  const { parent } = node
  if (ts.isPropertyAccessExpression(parent)) return [parent.name.text]
  if (ts.isVariableDeclaration(parent) && ts.isObjectBindingPattern(parent.name) && parent.name.elements.every((element) => !element.dotDotDotToken)) {
    return parent.name.elements.map((element) => (element.propertyName ?? element.name).text)
  }
  return null
}

/** The core modules the product's code imports, each with the names it uses: `{ values, types }`, sorted. */
function readImports(repoRoot = REPO_ROOT) {
  const src = path.join(repoRoot, "src")
  const idOf = (file) => path.relative(src, file).split(path.sep).join("/").replace(/\.ts$/u, "")
  const found = new Map()
  const names = (id) => {
    if (!found.has(id)) found.set(id, { values: new Set(), types: new Set() })
    return found.get(id)
  }
  for (const file of sourceFiles(src)) {
    if (!isButlerCode(idOf(file))) continue
    const source = ts.createSourceFile(file, fs.readFileSync(file, "utf8"), ts.ScriptTarget.Latest, true)
    const coreModule = (specifier) => {
      if (Object.hasOwn(ALIASES, specifier)) return ALIASES[specifier]
      if (!specifier.startsWith(".")) return null
      const base = path.join(path.dirname(file), specifier.replace(/\.(?:js|ts)$/u, ""))
      const target = [`${base}.ts`, path.join(base, "index.ts")].find((candidate) => fs.existsSync(candidate))
      const id = target && idOf(target)
      return id && !isButlerCode(id) ? id : null
    }
    const visit = (node) => {
      if ((ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) && node.moduleSpecifier) {
        const id = coreModule(node.moduleSpecifier.text)
        const clause = ts.isImportDeclaration(node) ? node.importClause : node
        const bindings = clause && (ts.isImportDeclaration(node) ? clause.namedBindings : clause.exportClause)
        if (id) names(id)
        if (id && bindings && !bindings.elements) throw new Error(`${idOf(file)} imports all of ${id}; name what it uses, so the list can say it`)
        if (id && bindings) for (const element of bindings.elements) names(id)[clause.isTypeOnly || element.isTypeOnly ? "types" : "values"].add((element.propertyName ?? element.name).text)
      }
      // `await import("../x")` and `import("../x").Name`: the names it takes are read from `const { a } = await import(…)` and `(await import(…)).a`.
      if (ts.isCallExpression(node) && (node.expression.kind === ts.SyntaxKind.ImportKeyword || node.expression.getText(source) === "require") && node.arguments[0] && ts.isStringLiteral(node.arguments[0])) {
        const id = coreModule(node.arguments[0].text)
        if (id) {
          const taken = namesTaken(node)
          if (!taken) throw new Error(`${idOf(file)} imports ${id} without naming what it uses; write \`const { name } = await import(…)\`, so the list can say it`)
          for (const name of taken) names(id).values.add(name)
        }
      }
      if (ts.isImportTypeNode(node)) {
        const id = coreModule(node.argument.literal.text)
        if (id && node.qualifier) names(id).types.add(node.qualifier.getText(source).split(".")[0])
      }
      if (ts.isModuleDeclaration(node) && ts.isStringLiteral(node.name)) {
        const id = coreModule(node.name.text)
        if (id) names(id)
      }
      ts.forEachChild(node, visit)
    }
    visit(source)
  }
  return Object.fromEntries([...found].sort(([a], [b]) => a < b ? -1 : 1).map(([id, { values, types }]) => [id, {
    values: [...values].sort(),
    types: [...types].filter((name) => !values.has(name)).sort(),
  }]))
}

/** The package's `exports`: its own two entries, then each open module. */
function exportsFor(contract, current) {
  const own = Object.fromEntries(Object.entries(current).filter(([, target]) => typeof target === "string"))
  return { ...own, ...Object.fromEntries(Object.keys(contract).map((id) => [`./${id}`, { types: `./dist/${id}.d.ts`, default: `./dist/${id}.js` }])) }
}

/** Deletes each `.d.ts` in dist that no open module reaches. A built module without one had none to reach (a handwritten `.d.ts`), which the packed-package check reports. */
function pruneTypes(repoRoot) {
  const dist = path.join(repoRoot, "dist")
  const waiting = Object.keys(JSON.parse(fs.readFileSync(path.join(repoRoot, CONTRACT), "utf8"))).map((id) => path.join(dist, `${id}.d.ts`))
  const reached = new Set()
  while (waiting.length > 0) {
    const file = waiting.pop()
    if (reached.has(file) || !fs.existsSync(file)) continue
    reached.add(file)
    for (const { fileName } of ts.preProcessFile(fs.readFileSync(file, "utf8"), true, true).importedFiles) {
      if (!fileName.startsWith(".")) continue
      const base = path.join(path.dirname(file), fileName.replace(/\.js$/u, ""))
      waiting.push(`${base}.d.ts`, path.join(base, "index.d.ts"))
    }
  }
  const all = fs.readdirSync(dist, { recursive: true }).filter((name) => name.endsWith(".d.ts")).map((name) => path.join(dist, name))
  for (const file of all) if (!reached.has(file)) fs.rmSync(file)
  return { kept: reached.size, removed: all.length - reached.size }
}

function main(args, repoRoot = REPO_ROOT, write = (text) => process.stdout.write(text)) {
  if (args.includes("--prune-types")) {
    const { kept, removed } = pruneTypes(repoRoot)
    write(`extension api: kept ${kept} type declarations, removed ${removed} that no open module reaches\n`)
    return 0
  }
  const contractPath = path.join(repoRoot, CONTRACT)
  const packagePath = path.join(repoRoot, "package.json")
  const imports = readImports(repoRoot)
  const pkg = JSON.parse(fs.readFileSync(packagePath, "utf8"))
  const contractText = `${JSON.stringify(imports, null, 2)}\n`
  const packageText = `${JSON.stringify({ ...pkg, exports: exportsFor(imports, pkg.exports) }, null, 2)}\n`
  if (args.includes("--write")) {
    fs.writeFileSync(contractPath, contractText)
    fs.writeFileSync(packagePath, packageText)
    write(`extension api: ${Object.keys(imports).length} modules written to ${CONTRACT} and package.json\n`)
    return 0
  }
  const stale = [
    ...(fs.existsSync(contractPath) && fs.readFileSync(contractPath, "utf8") === contractText ? [] : [CONTRACT]),
    ...(fs.readFileSync(packagePath, "utf8") === packageText ? [] : ["package.json"]),
  ]
  if (stale.length === 0) return 0
  write(`extension api: ${stale.join(" and ")} no longer match what the Butler's code imports. Run: node scripts/extension-api.cjs --write\n`)
  return 1
}

if (require.main === module) process.exitCode = main(process.argv.slice(2))

module.exports = { CONTRACT, exportsFor, isButlerCode, main, readImports }
