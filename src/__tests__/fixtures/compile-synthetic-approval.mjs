import * as fs from "node:fs"
import * as path from "node:path"
import { build } from "rolldown"

// Keep the CommonJS module boundaries and the workers' provider and identity mocks.
const workerDir = process.argv[2]
process.send("compile current sources")
await build({
  input: [
    "src/heart/core.ts", "src/heart/tool-approval.ts", "src/heart/approval-store.ts",
    "src/heart/config.ts", "src/heart/session-events.ts", "src/repertoire/tools.ts",
    "src/repertoire/tool-arguments.ts", "src/repertoire/tools-shell.ts",
  ],
  platform: "node",
  treeshake: false,
  external: [/^[^./]/, /^\.\/identity$/],
  output: { format: "cjs", dir: workerDir, preserveModules: true, preserveModulesRoot: "src", entryFileNames: "[name].js" },
})
process.send("link worker dependencies")
for (const dir of ["node_modules", "actions"]) {
  fs.symlinkSync(path.resolve(dir), path.join(workerDir, dir), "junction")
}
process.stdout.write("ready\n")
