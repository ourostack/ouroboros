// Checks the packed package the way a product built on the harness uses it: installed under node_modules, imported by
// name. It typechecks every module and name in docs/extension-api.json, loads each module, and loads a small product.
const fs = require("node:fs")
const path = require("node:path")

const PACKAGE = "@ouro.bot/cli"
const MARKER = "extension api verified"

/** TypeScript that uses every name in the list, so a missing or renamed one fails to compile. */
function typecheckSource(contract) {
  const lines = []
  const used = []
  Object.entries(contract).forEach(([id, { values, types }], index) => {
    for (const [kind, names] of [["import", values], ["import type", types]]) {
      if (names.length > 0) lines.push(`${kind} { ${names.map((name) => `${name} as m${index}_${name}`).join(", ")} } from "${PACKAGE}/${id}"`)
    }
    used.push(...values.map((name) => `m${index}_${name}`))
  })
  return `${lines.join("\n")}
import type { OuroProduct } from "${PACKAGE}/heart/product/types"
declare module "${PACKAGE}/heart/product/types" { interface ProductToolContext { fixtureHouse?: { rooms: number } } }
export const used: unknown[] = [${used.join(", ")}]
export const product: OuroProduct = { seamVersion: 1, id: "fixture", agents: ["fixture"], relationships: { owner: "boss", household: "guest", event: "alarm", agentPeer: "colleague" } }
`
}

/** JavaScript that loads each module by name, checks its values, and asks one of them about a product the harness loaded. */
const RUN_SOURCE = `
const path = require("node:path")
const contract = require("./contract.json")
for (const [id, { values }] of Object.entries(contract)) {
  const loaded = require("${PACKAGE}/" + id)
  for (const name of values) if (loaded[name] === undefined) throw new Error(id + " no longer exports " + name)
}
let closed = null
try { require("${PACKAGE}/dist/heart/daemon/daemon.js") } catch (error) { closed = error.code }
if (closed !== "ERR_PACKAGE_PATH_NOT_EXPORTED") throw new Error("a module outside the list is open: " + closed)
const { product } = require("./fixture.js")
require(path.join(__dirname, "node_modules", "@ouro.bot", "cli", "dist", "heart", "product", "active.js")).loadProduct("/opt/fixture/product.js", () => ({ product }))
const owner = require("${PACKAGE}/heart/product/active").requiredRelationshipProfileId("owner")
if (owner !== "boss") throw new Error("the product's own import sees another copy of the harness")
console.log("${MARKER}")
process.exit(0)
`

/** `installDir` already has the packed package in its node_modules; `env` keeps the run out of the real home folder. */
function runExtensionApiSmoke({ installDir, contract, env }, deps) {
  const options = { cwd: installDir, encoding: "utf-8", stdio: ["ignore", "pipe", "pipe"], env }
  try {
    fs.writeFileSync(path.join(installDir, "contract.json"), JSON.stringify(contract))
    fs.writeFileSync(path.join(installDir, "fixture.ts"), typecheckSource(contract))
    fs.writeFileSync(path.join(installDir, "run.cjs"), RUN_SOURCE)
    // skipLibCheck stays off: with it on, a declaration missing from the package turns its types into `any` without an error.
    // A product installs @types/better-sqlite3 itself, as it does @types/node.
    fs.writeFileSync(path.join(installDir, "tsconfig.json"), JSON.stringify({
      compilerOptions: { target: "ES2022", module: "node16", moduleResolution: "node16", strict: true, skipLibCheck: false, esModuleInterop: true, typeRoots: [deps.typeRoots], types: ["node"], paths: { "better-sqlite3": [path.join(deps.typeRoots, "better-sqlite3")] } },
      files: ["fixture.ts"],
    }))
    deps.execFileSync(deps.execPath, [deps.resolveTsc(), "-p", "tsconfig.json"], options)
    const output = deps.execFileSync(deps.execPath, ["run.cjs"], options)
    const ok = output.includes(MARKER)
    return { ok, output, message: ok ? `installed package opens its ${Object.keys(contract).length} extension modules, with types` : `installed package's extension check did not print: ${MARKER}` }
  } catch (error) {
    return { ok: false, output: `${error.stdout ?? ""}${error.stderr ?? ""}`, message: `installed package's extension modules failed: ${error.message}` }
  }
}

module.exports = { MARKER, runExtensionApiSmoke, typecheckSource }
