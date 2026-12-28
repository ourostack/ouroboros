// Preloaded only in the synthetic Desk. Its detached pushes ignore stdio, so closing the
// MCP transport doesn't join them. Record each launch in the parent and exit in the worker.
// Desk may start the worker through a shell that waits its turn, then becomes the worker under the same process number.
const { subscribe } = require("node:diagnostics_channel")
const fs = require("node:fs")
const path = require("node:path")
const { isMainThread } = require("node:worker_threads")

const receipt = (pid) => path.join(process.env.HOME, `push-${pid}`)
const isPush = (script) => path.basename(script ?? "") === "sync-push.js"

subscribe("child_process", ({ process: child }) => {
  child.once("spawn", () => {
    if (child.spawnargs.some(isPush)) fs.writeFileSync(receipt(child.pid), "")
  })
})

if (isMainThread && isPush(process.argv[1])) {
  process.once("exit", (code) => fs.writeFileSync(`${receipt(process.pid)}.exit`, String(code)))
}
