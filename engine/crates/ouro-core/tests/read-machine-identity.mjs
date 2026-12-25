import assert from "node:assert/strict"
import { isBuiltin, registerHooks } from "node:module"
import { extname } from "node:path"

// Node strips types itself. Resolve only the extensionless relative imports in v1 source.
registerHooks({
  resolve(name, context, next) {
    if (isBuiltin(name)) return next(name, context)
    assert.ok(name.startsWith("./") || name.startsWith("../"), `Unexpected dependency: ${name}`)
    return next(extname(name) ? name : `${name}.ts`, context)
  },
})

const [homeDir, expectedId] = process.argv.slice(2)
assert.ok(homeDir && expectedId)
const { loadOrCreateMachineIdentity } = await import("../../../../src/heart/machine-identity.ts")
const identity = loadOrCreateMachineIdentity({
  homeDir,
  hostname: () => "unit-host",
  randomId: () => { throw new Error("v1 tried to replace the v2 ID") },
})
assert.equal(identity.machineId, expectedId)
process.stdout.write(`Node ${process.version}: v1 read the same machine ID from the file just written by v2\n`)
