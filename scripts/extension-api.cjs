#!/usr/bin/env node
// The modules a product built on the harness may import, and the names it uses from each: docs/extension-api.json.
// package.json opens exactly these modules (`@ouro.bot/cli/heart/identity`), and nothing else of the harness.
//
// The list is a contract kept by hand: products in other repositories (the Media Server Butler, ourostack/butler) build
// against it. Add a module or a name when a product needs it. Taking one away breaks the products that use it.
// scripts/extension-api-smoke.cjs compiles and loads every name in it from the packed package.
//   node scripts/extension-api.cjs           checks that each module exists and package.json opens exactly these
//   node scripts/extension-api.cjs --write   updates package.json from the list
//   node scripts/extension-api.cjs --prune-types   after a build: deletes the declarations no open module leads to, since
//                                                  every install of the harness carries what the package ships
const fs = require("node:fs")
const path = require("node:path")
const ts = require("typescript")

const REPO_ROOT = path.resolve(__dirname, "..")
const CONTRACT = "docs/extension-api.json"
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
  const contract = JSON.parse(fs.readFileSync(path.join(repoRoot, CONTRACT), "utf8"))
  const missing = Object.keys(contract).filter((id) => !fs.existsSync(path.join(repoRoot, "src", `${id}.ts`)))
  if (missing.length > 0) {
    write(`extension api: ${CONTRACT} lists modules that are gone: ${missing.join(", ")}. Products in other repositories import them, so keep each one, or give it a file at that path that re-exports what moved.\n`)
    return 1
  }
  const packagePath = path.join(repoRoot, "package.json")
  const pkg = JSON.parse(fs.readFileSync(packagePath, "utf8"))
  const packageText = `${JSON.stringify({ ...pkg, exports: exportsFor(contract, pkg.exports) }, null, 2)}\n`
  if (args.includes("--write")) {
    fs.writeFileSync(packagePath, packageText)
    write(`extension api: package.json opens ${Object.keys(contract).length} modules\n`)
    return 0
  }
  if (fs.readFileSync(packagePath, "utf8") === packageText) return 0
  write(`extension api: package.json does not open exactly the modules in ${CONTRACT}. Run: node scripts/extension-api.cjs --write\n`)
  return 1
}

if (require.main === module) process.exitCode = main(process.argv.slice(2))

module.exports = { CONTRACT, exportsFor, main }
