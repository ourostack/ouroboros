const path = require("path")
const [dist, root, who, rounds] = process.argv.slice(2)
const { refreshContextLossSentinel } = require(path.join(dist, "heart/context-loss-sentinel.js"))
;(async () => {
  for (let i = 0; i < Number(rounds); i++) {
    await refreshContextLossSentinel("overlap", root, {
      trigger: "daemon_startup",
      createReceiptId: () => `w${who}-${String(i).padStart(4, "0")}`,
      daemonHealthResults: [{ name: "disk-space", status: i % 2 ? "critical" : "ok", message: `writer ${who} round ${i}` }],
      gitStatus: () => ({ ok: true, porcelain: "" }),
    })
  }
})().catch((error) => { console.error(error); process.exit(1) })
