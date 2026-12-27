const { spawn, execFileSync } = require("child_process"); const fs = require("fs"); const os = require("os"); const path = require("path")
const dists = { old: process.env.OLD, new: process.env.NEW }
const cli = (d) => path.join(d, "dist/heart/daemon/ouro-entry.js")
const cases = [
  ["old", "old", 541], ["new", "new", 541], ["new", "old", 541], ["old", "new", 541], ["new", "new", 0],
  ["old", "old", 60, 20], ["new", "new", 60, 20],
].filter(([c, s]) => !process.env.ONLY_NEW || c === "new" || s === "new")
async function one([client, server, seconds, leaves]) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "probe-"))
  const id = path.join(root, "client.json")
  const who = execFileSync(process.execPath, [cli(dists[client]), "a2a", "identity", "--identity-file", id], { encoding: "utf8" })
  const did = /did:key:\w+/.exec(who)[0]
  const script = path.join(dists[server], ".probe-server.cjs"); fs.copyFileSync(path.join(__dirname, "server.cjs"), script)
  const srv = spawn(process.execPath, [script, path.join(dists[server], "dist"), root, String(seconds), did], { stdio: ["ignore", "pipe", "inherit"] })
  const card = await new Promise((ok, no) => { let b = ""; srv.stdout.on("data", (d) => { b += d; const m = /^http\S+$/m.exec(b); if (m) ok(m[0]) }); srv.on("exit", () => no(new Error("server ended: " + b))) })
  const t = Date.now()
  const ask = spawn(process.execPath, [cli(dists[client]), "a2a", "message", "--to", card, "--text", "a made-up question", "--why", "the ouroboros-3953 session, asked to land issue 3953, is timing a slow answer; the agent here is a stand-in on a throwaway runner", "--identity-file", id], { stdio: ["ignore", "pipe", "pipe"] })
  let out = ""; ask.stdout.on("data", (d) => { out += d }); ask.stderr.on("data", (d) => { out += d })
  if (leaves) setTimeout(() => ask.kill("SIGKILL"), leaves * 1000)
  const code = await new Promise((r) => ask.on("exit", (c, s) => r(c ?? s)))
  const waited = Math.round((Date.now() - t) / 1000)
  // Give the server until its turn is over to record what became of it.
  await new Promise((r) => setTimeout(r, Math.max(0, (seconds - waited) * 1000) + 3000))
  const files = execFileSync("find", [path.join(root, "slow.ouro"), "-path", "*inbound-outcomes*", "-name", "*.json"], { encoding: "utf8" }).trim().split("\n").filter(Boolean)
  const outcomes = files.map((f) => { const o = JSON.parse(fs.readFileSync(f)); return `${o.outcome}${o.detail ? ` (${o.detail})` : ""}` })
  srv.kill("SIGKILL")
  return { node: process.version, client, server, turnSeconds: seconds || "never ends", ...(leaves ? { senderKilledAfter: leaves } : {}), waited, code, heard: out.trim().slice(-300), recorded: outcomes }
}
// What each case must show: the old pair loses a 541 s answer, any new end keeps it.
function wrong(r) {
  if (r.error) return true
  const rec = r.recorded.join()
  if (r.turnSeconds === "never ends") return !/stopped after 600 s/.test(r.heard)
  if (r.senderKilledAfter) return r.server === "new" ? !/^failed .*never got the reply/.test(rec) : rec !== "answered"
  const got = /the made-up answer/.test(r.heard)
  return r.client === "old" && r.server === "old" ? got || !/fetch failed/.test(r.heard) : !got || rec !== "answered"
}
one(["new", "new", 3]).then((quick) => {
  console.log("quick try first: " + JSON.stringify(quick))
  if (wrong(quick)) process.exit(1)
  return Promise.all(cases.map((c) => one(c).catch((e) => ({ case: c, error: String(e.stack) }))))
}).then((rows) => {
  for (const r of rows) console.log((wrong(r) ? "UNEXPECTED " : "as expected ") + JSON.stringify(r))
  process.exit(rows.some(wrong) ? 1 : 0)
})
